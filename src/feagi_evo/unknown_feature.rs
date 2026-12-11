//! Typed Python exception for a genome that names a feature this build does not read.
//!
//! A genome written by a newer FEAGI build can use a feature (today: a modulator type) that an
//! older reader has never heard of. That is not a corrupt genome: upgrading the reader is the
//! remedy, so it gets its own exception class that callers can tell apart from a plain
//! `ValueError`. The supported-feature list comes from the core library's own enums.

use feagi_data_structures::genomic::{supported_features, UnknownFeature};
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::PyDict;

pyo3::create_exception!(
    feagi_rust_py_libs.genome,
    UnknownFeatureError,
    PyValueError,
    "Raised when a genome names a feature (for example a modulator type) this build does not \
     read.\n\n\
     Subclasses `ValueError`, so callers that catch `ValueError` keep working. The remedy is \
     upgrading the reader, not repairing the genome. `str()` is the full message.\n\n\
     Instances raised by this module carry the attributes `kind` (str: the feature kind, for \
     example \"modulator_type\") and `value` (str: the unknown value the genome used). PyO3 \
     cannot subclass a native exception under abi3, so the attributes are set on the instance \
     when it is raised."
);

/// Build the typed exception for `feature`, with `message` as its text.
pub fn unknown_feature_to_pyerr(feature: &UnknownFeature, message: String) -> PyErr {
    Python::attach(|py| {
        let err = PyErr::new::<UnknownFeatureError, _>(message);
        let instance = err.value(py);
        let attributes = (|| -> PyResult<()> {
            instance.setattr("kind", feature.kind.as_str())?;
            instance.setattr("value", feature.value.as_str())?;
            Ok(())
        })();
        match attributes {
            Ok(()) => err,
            Err(attribute_error) => attribute_error,
        }
    })
}

/// Every feature this build reads: `{kind: [values]}`, derived from the library's own enums.
#[pyfunction]
#[pyo3(name = "supported_features")]
pub fn py_supported_features(py: Python<'_>) -> PyResult<Bound<'_, PyDict>> {
    let dict = PyDict::new(py);
    for (kind, values) in supported_features() {
        dict.set_item(kind.as_str(), values)?;
    }
    Ok(dict)
}

#[cfg(test)]
mod tests {
    use super::*;
    use feagi_data_structures::genomic::{FeatureKind, ModulatorKind};
    use pyo3::types::{PyAnyMethods, PyList, PyModule};

    fn with_python<R>(body: impl FnOnce(Python<'_>) -> R) -> R {
        Python::initialize();
        Python::attach(body)
    }

    #[test]
    fn typed_error_carries_kind_and_value_and_is_a_value_error() {
        with_python(|py| {
            let feature = UnknownFeature::new(FeatureKind::ModulatorType, "neuro.from_newer");
            let error = unknown_feature_to_pyerr(&feature, "boom".to_string());
            assert!(error
                .matches(py, py.get_type::<UnknownFeatureError>())
                .unwrap());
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
            assert_eq!(value.str().unwrap().to_string(), "boom");
        });
    }

    #[test]
    fn supported_features_lists_every_modulator_type() {
        with_python(|py| {
            let module = PyModule::new(py, "m").unwrap();
            module
                .add_function(wrap_pyfunction!(py_supported_features, &module).unwrap())
                .unwrap();
            let result = module
                .getattr("supported_features")
                .unwrap()
                .call0()
                .unwrap();
            let dict = result.cast::<PyDict>().unwrap();
            let list = dict
                .get_item("modulator_type")
                .unwrap()
                .expect("modulator_type key");
            let values: Vec<String> = list.cast::<PyList>().unwrap().extract().unwrap();
            assert_eq!(values.len(), ModulatorKind::all().len());
            assert!(values.contains(&"neuro.constant_leak".to_string()));
        });
    }

    const UNKNOWN_MODULATOR_GENOME: &str = r#"{
        "genome_schema_version": 7,
        "genome_id": "t-unknown-feature",
        "genome_title": "t",
        "version": "2.0",
        "blueprint": {
            "_____10c-_power-cx-__name-t": "Power",
            "_____10c-_power-cx-___bbx-i": 1,
            "_____10c-_power-cx-___bby-i": 1,
            "_____10c-_power-cx-___bbz-i": 1
        },
        "modulators": {
            "m1": {
                "type": "neuro.from_a_newer_build",
                "magnitude_percent": 10.0,
                "effect_duration_bursts": 1,
                "rest_bursts": 0,
                "driver_cortical_id": "_____10c-_power-cx-__name-t"
            }
        },
        "neuron_morphologies": {},
        "physiology": { "simulation_timestep": 0.025, "max_age": 1 },
        "timestamp": 0.0
    }"#;

    #[test]
    fn genome_with_unknown_modulator_type_raises_the_typed_error() {
        use crate::feagi_evo::validator::{
            py_auto_fix_genome, py_validate_and_repair_genome, py_validate_genome,
        };
        with_python(|py| {
            let class = py.get_type::<UnknownFeatureError>();
            let errors = [
                py_validate_genome(UNKNOWN_MODULATOR_GENOME).err().unwrap(),
                py_auto_fix_genome(UNKNOWN_MODULATOR_GENOME).err().unwrap(),
                py_validate_and_repair_genome(UNKNOWN_MODULATOR_GENOME)
                    .err()
                    .unwrap(),
            ];
            for error in errors {
                assert!(error.matches(py, &class).unwrap());
                let value = error.value(py);
                assert_eq!(
                    value.getattr("value").unwrap().extract::<String>().unwrap(),
                    "neuro.from_a_newer_build"
                );
                assert!(value
                    .str()
                    .unwrap()
                    .to_string()
                    .contains("unknown modulator type"));
            }
        });
    }

    #[test]
    fn invalid_json_stays_a_plain_value_error() {
        use crate::feagi_evo::validator::py_validate_genome;
        with_python(|py| {
            let error = py_validate_genome("{ not json").err().unwrap();
            assert!(error.is_instance_of::<PyValueError>(py));
            assert!(!error
                .matches(py, py.get_type::<UnknownFeatureError>())
                .unwrap());
        });
    }
}
