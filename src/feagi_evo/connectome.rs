use feagi_data_structures::genomic::io_plates::{raw_io_plate_id, IO_PLATE_ID_PROPERTY};
use feagi_evolutionary::{convert_hierarchical_to_flat, load_genome_value_with_report};
use feagi_services::brain_artifact::{
    strip_io_reservations_from_brain_artifact, supported_brain_artifact_versions,
    validate_and_migrate_brain_artifact, BrainArtifactStripReport, SupportedArtifactVersions,
};
use feagi_services::connectome::{
    load_connectome_from_bytes, save_connectome_to_bytes, ConnectomeError,
};
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyModule};
use sha2::{Digest, Sha256};

/// Where a connectome artifact keeps its manifest (the library doesn't export the name)
const MANIFEST_TAG: &str = "brain_artifact_manifest";

pyo3::create_exception!(
    feagi_rust_py_libs.connectome,
    UnsupportedArtifactVersionError,
    PyValueError,
    "Raised when a connectome artifact was written by a newer FEAGI build than this one reads.\n\n\
     Subclasses `ValueError`, so callers that catch `ValueError` keep working. The remedy is \
     upgrading the reader, not repairing the file. `str()` is the full message \
     (\"Connectome validation failed: ...\").\n\n\
     Instances raised by this module carry the attributes `component` (str: \"contract\", \
     \"container\", \"connectome_schema\" or \"genome_schema\"), `artifact_version` (int, \
     version found in the artifact) and `supported_version` (int, highest version this build \
     reads for that component). PyO3 cannot subclass a native exception under abi3, so the \
     attributes are set on the instance when it is raised."
);

/// Convert a core connectome error to the Python exception documented for this module.
///
/// `UnsupportedArtifactVersion` becomes `UnsupportedArtifactVersionError` with its
/// `component`, `artifact_version` and `supported_version` attributes set; every other error is
/// a plain `ValueError` with the same "Connectome validation failed: ..." message.
fn connectome_error_to_pyerr(error: ConnectomeError) -> PyErr {
    let message = format!("Connectome validation failed: {error}");
    match error {
        ConnectomeError::UnsupportedArtifactVersion {
            component,
            artifact_version,
            supported_version,
        } => Python::attach(|py| {
            let err = PyErr::new::<UnsupportedArtifactVersionError, _>(message);
            let instance = err.value(py);
            let attributes = (|| -> PyResult<()> {
                instance.setattr("component", component.as_str())?;
                instance.setattr("artifact_version", artifact_version)?;
                instance.setattr("supported_version", supported_version)?;
                Ok(())
            })();
            match attributes {
                Ok(()) => err,
                Err(attribute_error) => attribute_error,
            }
        }),
        ConnectomeError::UnknownFeature { ref feature, .. } => {
            crate::feagi_evo::unknown_feature::unknown_feature_to_pyerr(feature, message)
        }
        _ => PyValueError::new_err(message),
    }
}

/// Validate and migrate a connectome artifact using FEAGI core.
///
/// Returns immutable migrated bytes and a JSON compatibility report. Invalid,
/// corrupt, future-version, or semantically inconsistent artifacts raise
/// `ValueError` and produce no output artifact. An artifact newer than this build
/// supports raises `UnsupportedArtifactVersionError` (a `ValueError` subclass).
#[pyfunction]
#[pyo3(name = "validate_and_migrate_connectome")]
pub fn py_validate_and_migrate_connectome(connectome_bytes: &[u8]) -> PyResult<(Vec<u8>, String)> {
    let result =
        feagi_services::brain_artifact::validate_and_migrate_brain_artifact(connectome_bytes)
            .map_err(connectome_error_to_pyerr)?;
    let report_json = serde_json::to_string(&result.report).map_err(|error| {
        PyErr::new::<pyo3::exceptions::PyRuntimeError, _>(format!(
            "Failed to serialize connectome report: {error}"
        ))
    })?;
    Ok((result.artifact_bytes, report_json))
}

/// Strip the IO reservations from a connectome artifact that leaves its experiment.
///
/// Takes artifact bytes and returns `(bytes, report)`. The embedded genome loses every
/// `io_plates` record, `io_plate_id` and owner/scope value, the plated IO areas are unwired,
/// and every synapse touching a plated IO area is deleted. All other synapses (weights,
/// modulation groups), memory neurons and replay records are kept. The input is not modified; a
/// second pass returns identical bytes. `report` is a dict with `plated_areas` (list of str),
/// `io_plates_removed` (int), `synapses_removed` (int), `removed_by_area_pair` (list of
/// `[source_id, target_id, count]`), `plastic_mappings_removed` and
/// `learning_frozen_mappings_removed` (int). Invalid artifacts raise `ValueError`; an artifact
/// without an embedded genome is rejected.
#[pyfunction]
#[pyo3(name = "strip_io_reservations_from_connectome")]
pub fn py_strip_io_reservations_from_connectome<'py>(
    py: Python<'py>,
    connectome_bytes: &[u8],
) -> PyResult<(Vec<u8>, Bound<'py, PyAny>)> {
    let (bytes, report) = strip_io_reservations_from_brain_artifact(connectome_bytes)
        .map_err(connectome_error_to_pyerr)?;
    Ok((bytes, report_to_dict(py, &report)?))
}

/// Strip the IO reservations from a connectome artifact that leaves its experiment and keep the
/// wiring. Only the owners go (`io_plates`, every `io_plate_id`), so the areas arrive unassigned
/// with all their mappings and synapses. The change history goes too: it names accounts. The library's strip then finds no owned area: it unwires
/// nothing and still normalizes and checks. An artifact without owners and history goes to it unchanged.
fn strip_keeping_wiring(
    connectome_bytes: &[u8],
) -> Result<(Vec<u8>, BrainArtifactStripReport), ConnectomeError> {
    let Some(unowned) = remove_owners(connectome_bytes)? else {
        return strip_io_reservations_from_brain_artifact(connectome_bytes);
    };
    let (bytes, mut report) = strip_io_reservations_from_brain_artifact(&unowned.bytes)?;
    report.plated_areas = unowned.plated_areas;
    report.io_plates_removed = unowned.io_plates_removed;
    Ok((bytes, report))
}

struct Unowned {
    bytes: Vec<u8>,
    plated_areas: Vec<String>,
    io_plates_removed: usize,
}

/// Whether the genome of a file that can't be migrated names owners or changes. The library's strip
/// looks only for the plate records and the flat plate ids, not `io_plate_id` or the history.
fn names_owners_or_history(connectome_bytes: &[u8]) -> bool {
    let Some(genome) = load_connectome_from_bytes(connectome_bytes)
        .ok()
        .and_then(|snapshot| snapshot.genome_json)
    else {
        return false;
    };
    genome.contains(IO_PLATE_ID_PROPERTY)
        || match serde_json::from_str::<serde_json::Value>(&genome) {
            Ok(genome) => genome
                .get("change_history")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|changes| !changes.is_empty()),
            Err(_) => genome.contains("change_history"),
        }
}

/// The artifact in the current format without owners and change history, or `None` when it has
/// neither. An artifact that can't be migrated and names one of them is refused; any other is also
/// `None`, and the library's strip then decides about it.
fn remove_owners(connectome_bytes: &[u8]) -> Result<Option<Unowned>, ConnectomeError> {
    let migrated = match validate_and_migrate_brain_artifact(connectome_bytes) {
        Ok(migrated) => migrated,
        Err(error) if names_owners_or_history(connectome_bytes) => return Err(error),
        Err(_) => return Ok(None),
    };
    let mut snapshot = load_connectome_from_bytes(&migrated.artifact_bytes)?;
    let Some(genome_json) = snapshot.genome_json.as_deref() else {
        return Ok(None);
    };
    let broken = |error: &dyn std::fmt::Display| {
        ConnectomeError::BrainArtifact(format!("could not remove the owners: {error}"))
    };
    let genome = serde_json::from_str(genome_json).map_err(|e| broken(&e))?;
    let (mut genome, _) = load_genome_value_with_report(genome).map_err(|e| broken(&e))?;
    let mut plated_areas: Vec<String> = genome
        .cortical_areas
        .values()
        .filter(|area| raw_io_plate_id(area).is_some())
        .map(|area| area.cortical_id.as_base_64())
        .collect();
    plated_areas.sort();
    let io_plates_removed = genome.io_plates.len();
    if plated_areas.is_empty() && io_plates_removed == 0 && genome.change_history.is_empty() {
        return Ok(None);
    }
    genome.change_history.clear();
    genome.io_plates.clear();
    for area in genome.cortical_areas.values_mut() {
        area.properties.remove(IO_PLATE_ID_PROPERTY);
    }
    let flat = convert_hierarchical_to_flat(&genome).map_err(|e| broken(&e))?;
    // The manifest's digest covers the genome with its keys sorted
    let canonical = serde_json::to_string(&sorted_keys(&flat)).map_err(|e| broken(&e))?;
    let mut manifest = migrated.manifest;
    manifest.genome_sha256 = Some(format!("{:x}", Sha256::digest(canonical.as_bytes())));
    snapshot.metadata.tags.insert(
        MANIFEST_TAG.to_string(),
        serde_json::to_string(&manifest).map_err(|e| broken(&e))?,
    );
    snapshot.genome_json = Some(canonical);
    Ok(Some(Unowned {
        bytes: save_connectome_to_bytes(&snapshot)?,
        plated_areas,
        io_plates_removed,
    }))
}

/// `value` with every object's keys in order, also when `serde_json` keeps insertion order.
fn sorted_keys(value: &serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    match value {
        Value::Object(object) => {
            let sorted: std::collections::BTreeMap<&String, &Value> = object.iter().collect();
            Value::Object(
                sorted
                    .into_iter()
                    .map(|(key, value)| (key.clone(), sorted_keys(value)))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.iter().map(sorted_keys).collect()),
        scalar => scalar.clone(),
    }
}

/// Like `strip_io_reservations_from_connectome`, but every mapping and synapse is kept, and the
/// genome's change history is removed.
///
/// Returns `(bytes, report)` with the same report keys. `plated_areas` and `io_plates_removed`
/// name the owners removed; `synapses_removed` and the pair counts are 0. The input is not
/// modified. A second pass removes nothing more, but its bytes can differ. Raises `ValueError` as the other strip does.
#[pyfunction]
#[pyo3(name = "strip_io_reservations_from_connectome_keeping_wiring")]
pub fn py_strip_io_reservations_from_connectome_keeping_wiring<'py>(
    py: Python<'py>,
    connectome_bytes: &[u8],
) -> PyResult<(Vec<u8>, Bound<'py, PyAny>)> {
    let (bytes, report) =
        strip_keeping_wiring(connectome_bytes).map_err(connectome_error_to_pyerr)?;
    Ok((bytes, report_to_dict(py, &report)?))
}

fn report_to_dict<'py>(
    py: Python<'py>,
    report: &BrainArtifactStripReport,
) -> PyResult<Bound<'py, PyAny>> {
    let report_json = serde_json::to_string(report).map_err(|error| {
        PyErr::new::<pyo3::exceptions::PyRuntimeError, _>(format!(
            "Failed to serialize strip report: {error}"
        ))
    })?;
    py.import("json")?.call_method1("loads", (report_json,))
}

/// Highest artifact version this build reads, per component.
///
/// Returns a dict with int values under the keys `contract`, `container`,
/// `connectome_schema`, and `genome_schema`.
#[pyfunction]
#[pyo3(name = "supported_artifact_versions")]
pub fn py_supported_artifact_versions(py: Python<'_>) -> PyResult<Bound<'_, PyDict>> {
    supported_versions_to_dict(py, supported_brain_artifact_versions())
}

/// Build the Python dict for a set of supported artifact versions.
fn supported_versions_to_dict(
    py: Python<'_>,
    versions: SupportedArtifactVersions,
) -> PyResult<Bound<'_, PyDict>> {
    let dict = PyDict::new(py);
    dict.set_item("contract", versions.contract)?;
    dict.set_item("container", versions.container)?;
    dict.set_item("connectome_schema", versions.connectome_schema)?;
    dict.set_item("genome_schema", versions.genome_schema)?;
    Ok(dict)
}

/// Register the authoritative connectome compatibility module with Python.
pub fn register_module(py: Python, parent_module: &Bound<'_, PyModule>) -> PyResult<()> {
    let connectome_module = PyModule::new(py, "connectome")?;
    connectome_module.add_function(wrap_pyfunction!(
        py_validate_and_migrate_connectome,
        &connectome_module
    )?)?;
    connectome_module.add_function(wrap_pyfunction!(
        py_strip_io_reservations_from_connectome,
        &connectome_module
    )?)?;
    connectome_module.add_function(wrap_pyfunction!(
        py_strip_io_reservations_from_connectome_keeping_wiring,
        &connectome_module
    )?)?;
    connectome_module.add_function(wrap_pyfunction!(
        py_supported_artifact_versions,
        &connectome_module
    )?)?;
    connectome_module.add(
        "UnsupportedArtifactVersionError",
        py.get_type::<UnsupportedArtifactVersionError>(),
    )?;
    connectome_module.add_function(wrap_pyfunction!(
        crate::feagi_evo::unknown_feature::py_supported_features,
        &connectome_module
    )?)?;
    connectome_module.add(
        "UnknownFeatureError",
        py.get_type::<crate::feagi_evo::unknown_feature::UnknownFeatureError>(),
    )?;
    parent_module.add_submodule(&connectome_module)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use feagi_services::brain_artifact::ArtifactVersionComponent;
    use pyo3::types::PyAnyMethods;

    /// Run `body` with an initialized interpreter and the module registered on a scratch parent.
    fn with_module<R>(body: impl FnOnce(Python<'_>, &Bound<'_, PyModule>) -> R) -> R {
        Python::initialize();
        Python::attach(|py| {
            let parent = PyModule::new(py, "parent").expect("parent module");
            register_module(py, &parent).expect("register connectome");
            let module = parent.getattr("connectome").expect("connectome submodule");
            body(py, module.cast::<PyModule>().expect("module"))
        })
    }

    #[test]
    fn unsupported_version_raises_subclass_with_attributes() {
        with_module(|py, module| {
            let error = connectome_error_to_pyerr(ConnectomeError::UnsupportedArtifactVersion {
                component: ArtifactVersionComponent::GenomeSchema,
                artifact_version: 9,
                supported_version: 3,
            });
            let class = module
                .getattr("UnsupportedArtifactVersionError")
                .expect("class registered");
            assert!(error.matches(py, &class).expect("matches"));
            assert!(error.is_instance_of::<PyValueError>(py));
            let value = error.value(py);
            assert_eq!(
                value
                    .getattr("component")
                    .unwrap()
                    .extract::<String>()
                    .unwrap(),
                "genome_schema"
            );
            assert_eq!(
                value
                    .getattr("artifact_version")
                    .unwrap()
                    .extract::<u32>()
                    .unwrap(),
                9
            );
            assert_eq!(
                value
                    .getattr("supported_version")
                    .unwrap()
                    .extract::<u32>()
                    .unwrap(),
                3
            );
            let text = value.str().unwrap().to_string();
            assert!(text.starts_with("Connectome validation failed: "), "{text}");
            assert!(
                text.ends_with("Brain artifact genome_schema v9 is newer than supported v3"),
                "{text}"
            );
        });
    }

    #[test]
    fn unknown_feature_raises_the_typed_error_with_kind_and_value() {
        with_module(|py, module| {
            let feature = feagi_data_structures::genomic::UnknownFeature::new(
                feagi_data_structures::genomic::FeatureKind::ModulatorType,
                "neuro.from_newer",
            );
            let error = connectome_error_to_pyerr(ConnectomeError::UnknownFeature {
                context: "modulator 'm1'".to_string(),
                feature,
            });
            let class = module
                .getattr("UnknownFeatureError")
                .expect("class registered");
            assert!(error.matches(py, &class).unwrap());
            assert!(error.is_instance_of::<PyValueError>(py));
            let value = error.value(py);
            assert_eq!(
                value.getattr("kind").unwrap().extract::<String>().unwrap(),
                "modulator_type"
            );
            assert_eq!(
                value.getattr("value").unwrap().extract::<String>().unwrap(),
                "neuro.from_newer"
            );
            assert!(value
                .str()
                .unwrap()
                .to_string()
                .starts_with("Connectome validation failed: "));
            assert!(module.getattr("supported_features").is_ok());
        });
    }

    #[test]
    fn every_component_maps_to_its_stable_name() {
        with_module(|py, _| {
            for (component, name) in [
                (ArtifactVersionComponent::Contract, "contract"),
                (ArtifactVersionComponent::Container, "container"),
                (
                    ArtifactVersionComponent::ConnectomeSchema,
                    "connectome_schema",
                ),
                (ArtifactVersionComponent::GenomeSchema, "genome_schema"),
            ] {
                let error =
                    connectome_error_to_pyerr(ConnectomeError::UnsupportedArtifactVersion {
                        component,
                        artifact_version: 2,
                        supported_version: 1,
                    });
                let got: String = error
                    .value(py)
                    .getattr("component")
                    .unwrap()
                    .extract()
                    .unwrap();
                assert_eq!(got, name);
            }
        });
    }

    #[test]
    fn other_errors_stay_plain_value_error_with_same_message() {
        with_module(|py, module| {
            let error = connectome_error_to_pyerr(ConnectomeError::ChecksumMismatch);
            let class = module.getattr("UnsupportedArtifactVersionError").unwrap();
            assert!(error.is_instance_of::<PyValueError>(py));
            assert!(!error.matches(py, &class).unwrap());
            assert!(error.get_type(py).is(py.get_type::<PyValueError>()));
            assert_eq!(
                error.value(py).str().unwrap().to_string(),
                "Connectome validation failed: Checksum mismatch: file may be corrupted"
            );
        });
    }

    #[test]
    fn invalid_bytes_raise_plain_value_error_through_the_pyfunction() {
        with_module(|py, _| {
            let error = py_validate_and_migrate_connectome(b"not a connectome")
                .expect_err("garbage must be rejected");
            assert!(error.get_type(py).is(py.get_type::<PyValueError>()));
            assert!(error
                .value(py)
                .str()
                .unwrap()
                .to_string()
                .starts_with("Connectome validation failed: "));
        });
    }

    #[test]
    fn supported_artifact_versions_matches_core() {
        with_module(|py, module| {
            let func = module.getattr("supported_artifact_versions").unwrap();
            let result = func.call0().unwrap();
            let dict = result.cast::<PyDict>().unwrap();
            let expected = supported_brain_artifact_versions();
            assert_eq!(dict.len(), 4);
            for (key, value) in [
                ("contract", expected.contract),
                ("container", expected.container),
                ("connectome_schema", expected.connectome_schema),
                ("genome_schema", expected.genome_schema),
            ] {
                let item = dict.get_item(key).unwrap().expect(key);
                assert!(item.is_instance_of::<pyo3::types::PyInt>());
                assert_eq!(item.extract::<u32>().unwrap(), value);
            }
            let _ = py;
        });
    }

    const OWNER: &str = "0190aaaa-bbbb-7ccc-8ddd-eeeeffff0001";
    const SCOPE: &str = "scope-secret-xyz";

    fn assert_no_reservations(text: &str) {
        for needle in [
            "io_plates",
            "ioplid-t",
            "io_plate_id",
            "plate-one",
            OWNER,
            SCOPE,
            "reservation_scope",
        ] {
            assert!(!text.contains(needle), "output still has {needle}");
        }
    }

    /// Flat genome with three wired IO areas; the first one holds a plate when `plated`.
    /// Wiring: 0 -> 1, 2 -> 0 (out of and into the plated area) and 1 -> 2.
    fn wired_genome(plated: bool) -> (serde_json::Value, [String; 3]) {
        use feagi_data_structures::genomic::cortical_area::{
            CorticalArea, CorticalAreaDimensions, CorticalAreaType, IOCorticalAreaConfigurationFlag,
        };
        use feagi_data_structures::genomic::io_plates::{set_area_io_plate_id, IoPlate};
        use feagi_evolutionary as evo;
        let mk = |group: u16, is_input: bool| {
            let id = IOCorticalAreaConfigurationFlag::Boolean.as_io_cortical_id(
                is_input,
                *b"abc",
                group.into(),
                0u8.into(),
            );
            let kind = if is_input {
                CorticalAreaType::BrainInput(IOCorticalAreaConfigurationFlag::Boolean)
            } else {
                CorticalAreaType::BrainOutput(IOCorticalAreaConfigurationFlag::Boolean)
            };
            CorticalArea::new(
                id,
                group as u32,
                format!("io{group}"),
                CorticalAreaDimensions::new(1, 1, 1).unwrap(),
                (0, 0, 0).into(),
                kind,
            )
            .unwrap()
        };
        let mut list = [mk(1, true), mk(2, true), mk(3, false)];
        let ids = [0, 1, 2].map(|i: usize| list[i].cortical_id.as_base_64());
        for (source, target) in [(0, 1), (2, 0), (1, 2)] {
            list[source].properties.insert(
                "cortical_mapping_dst".to_string(),
                serde_json::json!({ ids[target].clone(): [{"morphology_id": "episodic_memory"}] }),
            );
        }
        let mut io_plates = std::collections::HashMap::new();
        if plated {
            set_area_io_plate_id(&mut list[0], Some("plate-one")).unwrap();
            io_plates.insert(
                "plate-one".to_string(),
                IoPlate {
                    owner_agent_uuid: OWNER.to_string(),
                    label: "unit".to_string(),
                    anchor: [0, 0, 0],
                    reservation_scope: Some(SCOPE.to_string()),
                    index_map: Default::default(),
                },
            );
        }
        let genome = evo::RuntimeGenome {
            metadata: evo::GenomeMetadata {
                genome_id: "share".to_string(),
                genome_title: "Share".to_string(),
                genome_description: String::new(),
                version: "3.0".to_string(),
                timestamp: 1.0,
                brain_regions_root: None,
            },
            cortical_areas: list.into_iter().map(|a| (a.cortical_id, a)).collect(),
            brain_regions: Default::default(),
            classifiers: Default::default(),
            io_plates,
            morphologies: evo::MorphologyRegistry::new(),
            modulators: evo::modulators::ModulatorRegistry::new(),
            physiology: evo::PhysiologyConfig::default(),
            signatures: evo::GenomeSignatures {
                genome: "0".to_string(),
                blueprint: "0".to_string(),
                physiology: "0".to_string(),
                morphologies: None,
            },
            stats: evo::GenomeStats::default(),
            change_history: Vec::new(),
        };
        (evo::convert_hierarchical_to_flat(&genome).unwrap(), ids)
    }

    /// Lite connectome with one synapse per wired pair and both pair lists filled.
    fn wired_connectome(plated: bool) -> Vec<u8> {
        let (genome, ids) = wired_genome(plated);
        connectome_of(genome, ids)
    }

    fn connectome_of(genome: serde_json::Value, ids: [String; 3]) -> Vec<u8> {
        use feagi_npu_neural::types::connectome::{
            ConnectomeMetadata, ConnectomePersistMode, ConnectomeSnapshot, SerializableNeuronArray,
            SerializableNeuronReference, SerializableSemanticSynapse, SerializableSynapseArray,
            CONNECTOME_SNAPSHOT_SCHEMA_VERSION,
        };
        let mut metadata = ConnectomeMetadata::default();
        metadata
            .tags
            .insert("lite_edge_encoding".to_string(), "semantic-v1".to_string());
        let reference = |id: &str| SerializableNeuronReference::Regular {
            cortical_id: id.to_string(),
            x: 0,
            y: 0,
            z: 0,
            neuron_index: 0,
        };
        let synapse = |s: usize, t: usize, weight: f32| SerializableSemanticSynapse {
            source: reference(&ids[s]),
            target: reference(&ids[t]),
            weight,
            postsynaptic_potential: 1.0,
            synapse_type: 0,
            delay_bursts: 1,
            edge_flags: 0,
            eligibility_trace: 0.0,
        };
        let pair = |s: usize, t: usize| (ids[s].clone(), ids[t].clone());
        let snapshot = ConnectomeSnapshot {
            version: CONNECTOME_SNAPSHOT_SCHEMA_VERSION,
            neurons: SerializableNeuronArray::default(),
            synapses: SerializableSynapseArray::default(),
            cortical_area_names: ahash::AHashMap::new(),
            burst_count: 0,
            power_amount: 1.0,
            fire_ledger_window: 1,
            metadata,
            persist_mode: ConnectomePersistMode::Lite,
            genome_json: Some(genome.to_string()),
            memory_area_ids: Vec::new(),
            learning_frozen_memory_areas: Vec::new(),
            learning_frozen_mappings: vec![pair(2, 0)],
            plastic_mappings: vec![pair(0, 1), pair(1, 2)],
            brain_region_ids: Vec::new(),
            long_term_memory_neurons: Vec::new(),
            long_term_memory_replay_frames: Vec::new(),
            lite_synapses: vec![synapse(0, 1, 0.9), synapse(2, 0, 0.7), synapse(1, 2, 0.5)],
        };
        feagi_services::connectome::save_connectome_to_bytes(&snapshot).expect("save")
    }

    /// Source, target and weight bits of every synapse.
    fn edges(
        synapses: &[feagi_npu_neural::types::connectome::SerializableSemanticSynapse],
    ) -> Vec<String> {
        let mut edges: Vec<String> = synapses
            .iter()
            .map(|s| format!("{:?}>{:?}:{}", s.source, s.target, s.weight.to_bits()))
            .collect();
        edges.sort();
        edges
    }

    /// `(source, target)` of every mapping in a flat genome.
    fn mappings(genome_json: &str) -> Vec<(String, String)> {
        let genome: serde_json::Value = serde_json::from_str(genome_json).unwrap();
        let (genome, _) = feagi_evolutionary::load_genome_value_with_report(genome).unwrap();
        let mut pairs = Vec::new();
        for area in genome.cortical_areas.values() {
            if let Some(map) = area
                .properties
                .get("cortical_mapping_dst")
                .and_then(|v| v.as_object())
            {
                for target in map.keys() {
                    pairs.push((area.cortical_id.as_base_64(), target.clone()));
                }
            }
        }
        pairs.sort();
        pairs
    }

    #[test]
    fn owners_go_and_the_wiring_stays() {
        use feagi_services::connectome::load_connectome_from_bytes;
        let bytes = wired_connectome(true);
        let before = load_connectome_from_bytes(&bytes).unwrap();
        let (out, report) = strip_keeping_wiring(&bytes).unwrap();
        let after = load_connectome_from_bytes(&out).unwrap();
        assert_eq!(edges(&after.lite_synapses), edges(&before.lite_synapses));
        assert_eq!(after.plastic_mappings, before.plastic_mappings);
        assert_eq!(
            after.learning_frozen_mappings,
            before.learning_frozen_mappings
        );
        let genome = after.genome_json.as_deref().unwrap();
        assert_eq!(
            mappings(genome),
            mappings(before.genome_json.as_deref().unwrap())
        );
        assert_eq!(mappings(genome).len(), 3);
        assert_no_reservations(genome);
        assert_eq!(report.io_plates_removed, 1);
        assert_eq!(report.plated_areas.len(), 1);
        assert_eq!(report.synapses_removed, 0);
        // The manifest digest fits the new genome, and a second pass changes nothing.
        let (again, _) = strip_keeping_wiring(&out).unwrap();
        assert_eq!(again, out);
    }

    #[test]
    fn a_brain_without_owners_is_stripped_as_before() {
        let bytes = wired_connectome(false);
        let (out, report) = strip_keeping_wiring(&bytes).unwrap();
        let (library, library_report) = strip_io_reservations_from_brain_artifact(&bytes).unwrap();
        assert_eq!(out, library);
        assert_eq!(report, library_report);
    }

    #[test]
    fn the_python_function_is_registered_and_keeps_every_synapse() {
        with_module(|_, module| {
            let result = module
                .getattr("strip_io_reservations_from_connectome_keeping_wiring")
                .unwrap()
                .call1((pyo3::types::PyBytes::new(
                    module.py(),
                    &wired_connectome(true),
                ),))
                .unwrap();
            let (out, report): (Vec<u8>, Bound<'_, PyAny>) = result.extract().unwrap();
            let removed: u64 = report
                .get_item("synapses_removed")
                .unwrap()
                .extract()
                .unwrap();
            assert_eq!(removed, 0);
            let after = feagi_services::connectome::load_connectome_from_bytes(&out).unwrap();
            assert_eq!(after.lite_synapses.len(), 3);
        });
    }

    fn lite_owned_with(edit: &dyn Fn(&mut serde_json::Value)) -> Vec<u8> {
        let (mut genome, ids) = wired_genome(true);
        edit(&mut genome);
        connectome_of(genome, ids)
    }

    fn mappings_of(genome: &str) -> Vec<(String, String)> {
        mappings(genome)
    }

    /// Full-mode file with one plate, from `feagi-evolutionary` 0.0.72 (Apache-2.0),
    /// `tests/fixtures/neutral_plated.connectome`.
    const PLATED_FULL: &[u8] = include_bytes!("../../tests/fixtures/neutral_plated.connectome");

    const CHANGER: &str = "nuid-secret";

    fn history() -> serde_json::Value {
        serde_json::json!([
            {"change_id": "c", "agent_id": CHANGER, "operation": {"kind": "update_cortical_area"}}
        ])
    }

    fn genome_of(bytes: &[u8]) -> String {
        feagi_services::connectome::load_connectome_from_bytes(bytes)
            .unwrap()
            .genome_json
            .unwrap()
    }

    /// `bytes` with its genome edited. The manifest is written anew unless `keep_manifest`.
    fn edited(
        bytes: &[u8],
        keep_manifest: bool,
        edit: impl FnOnce(&mut serde_json::Value),
    ) -> Vec<u8> {
        let mut snapshot = feagi_services::connectome::load_connectome_from_bytes(bytes).unwrap();
        let mut genome = serde_json::from_str(snapshot.genome_json.as_deref().unwrap()).unwrap();
        edit(&mut genome);
        snapshot.genome_json = Some(genome.to_string());
        if !keep_manifest {
            snapshot.metadata.tags.remove("brain_artifact_manifest");
        }
        feagi_services::connectome::save_connectome_to_bytes(&snapshot).unwrap()
    }

    fn assert_no_history(genome: &str) {
        assert!(!genome.contains("change_history"), "history kept");
        assert!(!genome.contains(CHANGER), "a changer is still named");
    }

    #[test]
    fn change_history_leaves_a_file_without_owners() {
        let bytes = edited(&wired_connectome(false), false, |g| {
            g["change_history"] = history()
        });
        assert!(genome_of(&bytes).contains(CHANGER));
        let (out, report) = strip_keeping_wiring(&bytes).unwrap();
        assert_no_history(&genome_of(&out));
        assert_eq!(report.synapses_removed, 0);
        assert_eq!(
            feagi_services::connectome::load_connectome_from_bytes(&out)
                .unwrap()
                .lite_synapses
                .len(),
            3
        );
    }

    #[test]
    fn a_full_file_keeps_every_synapse_and_loses_owners_and_history() {
        // The history, and pair lists to compare (by the file's own areas)
        let mut snapshot = feagi_services::connectome::load_connectome_from_bytes(&edited(
            PLATED_FULL,
            false,
            |g| g["change_history"] = history(),
        ))
        .unwrap();
        let ids: Vec<String> = snapshot.cortical_area_names.values().cloned().collect();
        if snapshot.plastic_mappings.is_empty() {
            snapshot.plastic_mappings = vec![(ids[0].clone(), ids[1].clone())];
        }
        if snapshot.learning_frozen_mappings.is_empty() {
            snapshot.learning_frozen_mappings = vec![(ids[1].clone(), ids[0].clone())];
        }
        let bytes = feagi_services::connectome::save_connectome_to_bytes(&snapshot).unwrap();
        let before = feagi_services::connectome::load_connectome_from_bytes(&bytes).unwrap();
        let (out, report) = strip_keeping_wiring(&bytes).unwrap();
        let after = feagi_services::connectome::load_connectome_from_bytes(&out).unwrap();
        assert_eq!(report.io_plates_removed, 1);
        assert_eq!(report.synapses_removed, 0);
        assert_eq!(before.synapses.count, 6);
        assert_eq!(after.synapses.count, 6);
        let value = |v: &_| serde_json::to_value(v).unwrap();
        assert_eq!(value(&after.synapses), value(&before.synapses));
        assert_eq!(after.plastic_mappings, before.plastic_mappings);
        assert_eq!(
            after.learning_frozen_mappings,
            before.learning_frozen_mappings
        );
        let genome = after.genome_json.unwrap();
        assert_eq!(
            mappings(&genome),
            mappings(before.genome_json.as_deref().unwrap())
        );
        assert_no_reservations(&genome);
        assert_no_history(&genome);
    }

    /// A record that no area names, and area ids without a record.
    #[test]
    fn owners_in_one_place_only_are_removed() {
        let record_only = |g: &mut serde_json::Value| {
            g["blueprint"]
                .as_object_mut()
                .unwrap()
                .retain(|key, _| !key.ends_with("ioplid-t"));
        };
        let ids_only = |g: &mut serde_json::Value| {
            g.as_object_mut().unwrap().remove("io_plates");
        };
        for (edit, records) in [
            (&record_only as &dyn Fn(&mut serde_json::Value), 1),
            (&ids_only, 0),
        ] {
            let bytes = lite_owned_with(edit);
            let (out, report) = strip_keeping_wiring(&bytes).unwrap();
            assert_eq!(report.io_plates_removed, records);
            assert_eq!(report.plated_areas.len(), 1 - records);
            assert_eq!(
                feagi_services::connectome::load_connectome_from_bytes(&out)
                    .unwrap()
                    .lite_synapses
                    .len(),
                3
            );
            assert_eq!(mappings_of(&genome_of(&out)).len(), 3);
            assert_no_reservations(&genome_of(&out));
        }
    }

    /// A lite file that can't be migrated: one synapse names an area the genome doesn't have.
    fn unmigratable(bytes: &[u8]) -> Vec<u8> {
        use feagi_npu_neural::types::connectome::SerializableNeuronReference;
        let mut snapshot = feagi_services::connectome::load_connectome_from_bytes(bytes).unwrap();
        if let SerializableNeuronReference::Regular { cortical_id, .. } =
            &mut snapshot.lite_synapses[0].target
        {
            *cortical_id = "bm90LXRoZXJlIQ==".to_string();
        }
        feagi_services::connectome::save_connectome_to_bytes(&snapshot).unwrap()
    }

    #[test]
    fn a_file_that_cannot_be_checked_is_refused() {
        // Unmigratable, with nothing the library's own strip looks for
        let ids_only = lite_owned_with(&|g| {
            g.as_object_mut().unwrap().remove("io_plates");
        });
        let history_only = edited(&wired_connectome(false), false, |g| {
            g["change_history"] = history()
        });
        for bytes in [unmigratable(&ids_only), unmigratable(&history_only)] {
            let genome = genome_of(&bytes);
            assert!(!genome.contains("\"io_plates\"") && !genome.contains("ioplid-t"));
            assert!(
                strip_keeping_wiring(&bytes).is_err(),
                "passed with its owners or history"
            );
        }
        // Tampered: the genome no longer fits the manifest's digest
        assert!(strip_keeping_wiring(
            &edited(PLATED_FULL, true, |g| g["genome_title"] = "other".into())
        )
        .is_err());
        // Written by a newer FEAGI
        let mut snapshot =
            feagi_services::connectome::load_connectome_from_bytes(PLATED_FULL).unwrap();
        let tag = snapshot
            .metadata
            .tags
            .get_mut("brain_artifact_manifest")
            .unwrap();
        let mut manifest: serde_json::Value = serde_json::from_str(tag).unwrap();
        manifest["contract_version"] = 99.into();
        *tag = manifest.to_string();
        assert!(strip_keeping_wiring(
            &feagi_services::connectome::save_connectome_to_bytes(&snapshot).unwrap()
        )
        .is_err());
    }
}
