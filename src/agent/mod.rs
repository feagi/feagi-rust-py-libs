//! The agent of the new FEAGI, for Python. It converts types and errors and releases Python's lock while it waits.
//! Every rule, default and timer is the agent library's

use feagi_core::interop::transport::zenoh::zenoh_configuration::ZenohConfigurationBuilder;
use feagi_core::io_units::{CorticalUnitSpawnRequest, Frames, MotorUnit, Placement, SensorUnit, Unit};
use feagi_core::pns::agent::{AgentEvent, FeagiAgent, FeagiAgentError, LostReason, SpectrumColumn, ValueShape};
use feagi_core::pns::description::{CommandStep, DescriptionRecord, UnitDescription};
use feagi_core::pns::motor_gate::SpeedLimit;
use feagi_core::pns::registration::{AgentUuidBytes, FeagiAgentIdentifier, UnitSet};
use feagi_core::pns::safe_stop::SafeStop;
use numpy::{IntoPyArray, PyArray1};
use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict};
use std::net::ToSocketAddrs;
use std::num::NonZeroU16;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError, Weak};
use std::thread;
use std::time::{Duration, Instant};

pyo3::create_exception!(feagi_rust_py_libs.agent, AgentError, PyRuntimeError);
pyo3::create_exception!(feagi_rust_py_libs.agent, NotConfirmedError, AgentError);
pyo3::create_exception!(feagi_rust_py_libs.agent, UnitRequestError, PyValueError);
pyo3::create_exception!(feagi_rust_py_libs.agent, ValueRefused, PyValueError);

/// The longest wait that can be asked for, so that the time stays in range
const LONGEST_WAIT_S: f64 = 3600.0;

fn wait_of(seconds: f64) -> PyResult<Duration> {
    if seconds.is_nan() || seconds < 0.0 {
        return Err(PyValueError::new_err("the time to wait must be 0 or more seconds"));
    }
    Ok(Duration::from_secs_f64(seconds.min(LONGEST_WAIT_S)))
}

/// Seconds as a time for the library to judge. What is no time at all becomes 0, which the library refuses
fn time_of(seconds: f64) -> Duration {
    Duration::try_from_secs_f64(seconds).unwrap_or(Duration::ZERO)
}

/// A sensor or motor to ask FEAGI for. The names are those of the core
#[pyclass(name = "UnitRequest", module = "feagi_rust_py_libs.agent", from_py_object)]
#[derive(Clone)]
pub struct PyUnitRequest {
    request: CorticalUnitSpawnRequest,
}

impl PyUnitRequest {
    fn with(
        unit: Unit,
        group: Option<u16>,
        channels: u16,
        frames: Option<&str>,
        placement: Option<&str>,
        channel_sizes: Option<Vec<(u8, [u32; 3])>>,
        depth: Option<u32>,
    ) -> PyResult<Self> {
        let channels = NonZeroU16::new(channels).ok_or_else(|| UnitRequestError::new_err("channels must be 1 or more"))?;
        let mut request = CorticalUnitSpawnRequest::new(unit).with_channels(channels);
        if let Some(group) = group {
            request = request.with_group(group);
        }
        if let Some(frames) = frames {
            request = request.with_frames(match frames {
                "absolute" => Frames::Absolute,
                "incremental" => Frames::Incremental,
                _ => return Err(UnitRequestError::new_err("frames must be 'absolute' or 'incremental'")),
            });
        }
        if let Some(placement) = placement {
            request = request.with_placement(match placement {
                "linear" => Placement::Linear,
                "fractional" => Placement::Fractional,
                _ => return Err(UnitRequestError::new_err("placement must be 'linear' or 'fractional'")),
            });
        }
        for (area, size) in channel_sizes.unwrap_or_default() {
            request = request
                .with_channel_size(area, size)
                .map_err(|error| UnitRequestError::new_err(error.to_string()))?;
        }
        if let Some(depth) = depth {
            request = with_depth(request, channels, depth)?;
        }
        Ok(Self { request })
    }
}

/// Every area of the unit with this many voxels along Z. Width and height stay as they were
fn with_depth(mut request: CorticalUnitSpawnRequest, channels: NonZeroU16, depth: u32) -> PyResult<CorticalUnitSpawnRequest> {
    let refused = |error: String| UnitRequestError::new_err(error);
    let areas: Vec<[u32; 3]> = request
        .check()
        .map_err(|error| refused(error.to_string()))?
        .areas(0)
        .map(|area| area.size())
        .collect();
    for (area, [width, height, _]) in areas.into_iter().enumerate() {
        let size = [width / u32::from(channels.get()), height, depth];
        request = request.with_channel_size(area as u8, size).map_err(|error| refused(error.to_string()))?;
    }
    request.check().map_err(|error| refused(error.to_string()))?;
    Ok(request)
}

fn named<T: Copy + core::fmt::Debug>(all: &[T], name: &str) -> PyResult<T> {
    all.iter()
        .copied()
        .find(|unit| format!("{unit:?}") == name)
        .ok_or_else(|| UnitRequestError::new_err(format!("there is no unit named '{name}'")))
}

#[pymethods]
impl PyUnitRequest {
    #[staticmethod]
    #[pyo3(signature = (unit, *, group=None, channels=1, frames=None, placement=None, channel_sizes=None, depth=None))]
    fn sensor(
        unit: &str,
        group: Option<u16>,
        channels: u16,
        frames: Option<&str>,
        placement: Option<&str>,
        channel_sizes: Option<Vec<(u8, [u32; 3])>>,
        depth: Option<u32>,
    ) -> PyResult<Self> {
        let unit = Unit::Sensor(named(SensorUnit::ALL, unit)?);
        Self::with(unit, group, channels, frames, placement, channel_sizes, depth)
    }

    #[staticmethod]
    #[pyo3(signature = (unit, *, group=None, channels=1, frames=None, placement=None, channel_sizes=None, depth=None))]
    fn motor(
        unit: &str,
        group: Option<u16>,
        channels: u16,
        frames: Option<&str>,
        placement: Option<&str>,
        channel_sizes: Option<Vec<(u8, [u32; 3])>>,
        depth: Option<u32>,
    ) -> PyResult<Self> {
        let unit = Unit::Motor(named(MotorUnit::ALL, unit)?);
        Self::with(unit, group, channels, frames, placement, channel_sizes, depth)
    }
}

/// What happened. `kind` is one of `nothing`, `connected`, `not_connected`, `burst`, `paused`, `lost`, `unknown`
#[pyclass(name = "Event", module = "feagi_rust_py_libs.agent", get_all)]
#[derive(Default)]
pub struct PyEvent {
    kind: &'static str,
    /// Of a burst
    burst: Option<u32>,
    newest_sensor_frame: Option<u32>,
    refused_frame: Option<u32>,
    refused: Option<String>,
    /// Set when the refused data frame was too old and the sensor is known
    too_old: Option<String>,
    is_dead: bool,
    burst_period_us: Option<u32>,
    /// Why no connection could be made
    error: Option<String>,
    /// `silence`, `registration_ended`, `brain_stopping`, `areas_changed`, `replaced` or `unknown`
    lost_reason: Option<&'static str>,
    /// Of `connected`: the group of each unit in the brain, in the order of the units
    groups: Option<Vec<u16>>,
    /// Of `connected`: places of the motors changed since motion was last allowed. If any, a person looks first
    changed_motors: Option<Vec<u16>>,
    /// Of `connected`: the same for sensors
    changed_sensors: Option<Vec<u16>>,
    /// Of `connected`: units the brain deleted, as they weren't asked for any more
    deleted_units: Option<u8>,
}

/// The places in the set, as a Python list. `u16`, as Python gets a list of `u8` as bytes
fn places(units: UnitSet) -> Vec<u16> {
    units.iter().map(u16::from).collect()
}

fn lost_reason(reason: LostReason) -> &'static str {
    match reason {
        LostReason::Silence => "silence",
        LostReason::BrainStopping => "brain_stopping",
        LostReason::AreasChanged => "areas_changed",
        LostReason::Replaced => "replaced",
        LostReason::RegistrationEnded => "registration_ended",
        _ => "unknown",
    }
}

fn event_of(agent: &FeagiAgent, event: AgentEvent) -> PyEvent {
    let kind = |kind| PyEvent {
        kind,
        ..PyEvent::default()
    };
    match event {
        AgentEvent::Nothing => kind("nothing"),
        AgentEvent::Connected {
            groups,
            changed_motors,
            changed_sensors,
            deleted_units,
        } => PyEvent {
            groups: Some(groups.to_vec()),
            changed_motors: Some(places(changed_motors)),
            changed_sensors: Some(places(changed_sensors)),
            deleted_units: Some(deleted_units),
            ..kind("connected")
        },
        AgentEvent::NotConnected(error) => PyEvent {
            error: Some(error.to_string()),
            ..kind("not_connected")
        },
        AgentEvent::Burst(report) => PyEvent {
            burst: Some(report.burst),
            newest_sensor_frame: report.newest_sensor_frame,
            refused_frame: report.refused.map(|(frame, _)| frame),
            refused: report.refused.map(|(_, error)| error.to_string()),
            too_old: agent.too_old(&report).map(|data| data.to_string()),
            is_dead: report.is_dead,
            burst_period_us: Some(report.burst_period_us),
            ..kind("burst")
        },
        AgentEvent::Paused => kind("paused"),
        AgentEvent::Lost(reason) => PyEvent {
            lost_reason: Some(lost_reason(reason)),
            ..kind("lost")
        },
        _ => kind("unknown"),
    }
}

fn value_error(error: FeagiAgentError) -> PyErr {
    ValueRefused::new_err(error.to_string())
}

/// How long a call waits for the agent before it takes it to be busy with an attempt to connect
const BUSY_AFTER: Duration = Duration::from_millis(20);
/// The longest one wait of the worker holds the agent
const WORKER_SLICE: Duration = Duration::from_millis(2);

type Shared = Arc<Mutex<Option<FeagiAgent>>>;

fn lock(agent: &Shared) -> MutexGuard<'_, Option<FeagiAgent>> {
    agent.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Leaves the network
fn leave(agent: &mut Option<FeagiAgent>) {
    if let Some(agent) = agent.take() {
        agent.disconnect();
    }
}

/// The workers of agents that are gone, for as long as they still run. An attempt of theirs could land after the
/// registration of a new agent with the same UUID, and replace it
static LEAVING: Mutex<Vec<(AgentUuidBytes, Weak<()>)>> = Mutex::new(Vec::new());

fn leaving() -> MutexGuard<'static, Vec<(AgentUuidBytes, Weak<()>)>> {
    LEAVING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Makes the calls to `next_event`, which can take seconds while FEAGI is away, one at a time. Ends when the `Agent` is
/// gone. Nothing waits for it to end
fn work(
    agent: &Shared,
    closing: &AtomicBool,
    untold_connected: &AtomicBool,
    before: &[Weak<()>],
    asked: &Receiver<Duration>,
    answers: &Sender<PyEvent>,
) {
    while let Ok(wait) = asked.recv() {
        let start = Instant::now();
        while before.iter().any(|worker| worker.strong_count() > 0) && start.elapsed() < wait {
            thread::sleep(WORKER_SLICE);
        }
        if before.iter().any(|worker| worker.strong_count() > 0) {
            let nothing = PyEvent {
                kind: "nothing",
                ..PyEvent::default()
            };
            if answers.send(nothing).is_err() {
                return;
            }
            continue;
        }
        let event = loop {
            let left = wait.saturating_sub(start.elapsed());
            {
                let mut held = lock(agent);
                if closing.load(Ordering::SeqCst) {
                    leave(&mut held);
                }
                let Some(agent) = held.as_mut() else { return };
                let event = agent.next_event(left.min(WORKER_SLICE));
                if !matches!(event, AgentEvent::Nothing) || start.elapsed() >= wait {
                    if matches!(event, AgentEvent::Connected { .. }) {
                        untold_connected.store(true, Ordering::SeqCst);
                    }
                    break event_of(agent, event);
                }
            }
            thread::sleep(Duration::from_micros(200));
        };
        if closing.load(Ordering::SeqCst) {
            leave(&mut lock(agent));
            return;
        }
        if answers.send(event).is_err() {
            return;
        }
    }
}

/// The calls to the worker, of which one at most is under way
struct Events {
    ask: Sender<Duration>,
    answers: Receiver<PyEvent>,
    is_asked: bool,
}

/// One agent on one connection. `next_event` has to be called often
#[pyclass(name = "Agent", module = "feagi_rust_py_libs.agent")]
pub struct PyAgent {
    agent: Shared,
    events: Mutex<Events>,
    closing: Arc<AtomicBool>,
    agent_uuid: AgentUuidBytes,
    worker: Weak<()>,
    /// The worker got `connected`, and the program didn't yet: motion can't be allowed before it did
    untold_connected: Arc<AtomicBool>,
    /// The last call found the agent held by an attempt: the next ones don't wait for it
    is_busy: AtomicBool,
}

impl PyAgent {
    /// Runs `call` without Python's lock. None while the agent is busy with an attempt to connect
    fn run_free<T: Send>(&self, py: Python<'_>, call: impl FnOnce(&mut FeagiAgent) -> T + Send) -> PyResult<Option<T>> {
        py.detach(|| {
            let start = Instant::now();
            loop {
                if self.closing.load(Ordering::SeqCst) {
                    return Err(AgentError::new_err("disconnected"));
                }
                let mut held = match self.agent.try_lock() {
                    Ok(held) => held,
                    Err(TryLockError::Poisoned(held)) => held.into_inner(),
                    Err(TryLockError::WouldBlock) => {
                        if self.is_busy.load(Ordering::SeqCst) || start.elapsed() >= BUSY_AFTER {
                            self.is_busy.store(true, Ordering::SeqCst);
                            return Ok(None);
                        }
                        thread::sleep(Duration::from_micros(100));
                        continue;
                    }
                };
                self.is_busy.store(false, Ordering::SeqCst);
                return match held.as_mut() {
                    Some(agent) => Ok(Some(call(agent))),
                    None => Err(AgentError::new_err("disconnected")),
                };
            }
        })
    }

    /// As [`Self::run_free`], for a call that must not be dropped without a word
    fn run<T: Send>(&self, py: Python<'_>, call: impl FnOnce(&mut FeagiAgent) -> T + Send) -> PyResult<T> {
        self.run_free(py, call)?
            .ok_or_else(|| {
                AgentError::new_err("Your program is still connecting to FEAGI or waiting for its answer. Try again shortly.")
            })
    }
}

impl PyAgent {
    fn give_speed_limit(&self, py: Python<'_>, unit: usize, channel: u16, limit: SpeedLimit) -> PyResult<()> {
        self.run(py, |agent| {
            agent.set_speed_limit(unit, channel, limit).map_err(|error| error.to_string())
        })?
        .map_err(ValueRefused::new_err)
    }

    fn give_pointer_speed_limit(&self, py: Python<'_>, unit: usize, channel: u16, axis: u8, limit: SpeedLimit) -> PyResult<()> {
        self.run(py, |agent| {
            agent
                .set_pointer_speed_limit(unit, channel, axis, limit)
                .map_err(|error| error.to_string())
        })?
        .map_err(ValueRefused::new_err)
    }

    fn remember_worker(&self) {
        if self.worker.strong_count() > 0 {
            leaving().push((self.agent_uuid, self.worker.clone()));
        }
    }
}

impl Drop for PyAgent {
    fn drop(&mut self) {
        // The worker ends by itself, as the sender of its calls goes with this
        self.closing.store(true, Ordering::SeqCst);
        match self.agent.try_lock() {
            Ok(mut held) => leave(&mut held),
            Err(_) => self.remember_worker(),
        }
    }
}

#[pymethods]
impl PyAgent {
    /// `name` may be empty. `host` and `port` say where FEAGI listens. A unit is named later by its place in `units`.
    /// FEAGI keeps this agent's areas by `agent_uuid`: make it once, keep it, and run one program per UUID
    #[new]
    #[pyo3(signature = (name, host, port, units, *, agent_uuid, shared_memory=None))]
    fn new(
        py: Python<'_>,
        name: &str,
        host: &str,
        port: u16,
        units: Vec<PyUnitRequest>,
        agent_uuid: &str,
        shared_memory: Option<bool>,
    ) -> PyResult<Self> {
        let agent_uuid = AgentUuidBytes::from_uuid_text(agent_uuid).map_err(|error| PyValueError::new_err(error.to_string()))?;
        let identifier = match name {
            "" => None,
            name => Some(FeagiAgentIdentifier::try_new(name).map_err(|error| PyValueError::new_err(error.to_string()))?),
        };
        let requests: Vec<_> = units.into_iter().map(|unit| unit.request).collect();
        let agent = py.detach(|| {
            let address = (host, port)
                .to_socket_addrs()
                .map_err(|error| AgentError::new_err(format!("the address {host}:{port} can't be read: {error}")))?
                .next()
                .ok_or_else(|| AgentError::new_err(format!("the address {host}:{port} can't be read")))?;
            let mut network = ZenohConfigurationBuilder::new();
            network.set_ws_client_target(address);
            if let Some(allow) = shared_memory {
                network.set_shared_memory(allow);
            }
            let network = network.build().map_err(|error| AgentError::new_err(error.to_string()))?;
            FeagiAgent::new(network, agent_uuid, identifier, &requests, SafeStop::LeftToController)
                .map_err(|error| UnitRequestError::new_err(error.to_string()))
        })?;
        let agent: Shared = Arc::new(Mutex::new(Some(agent)));
        let closing = Arc::new(AtomicBool::new(false));
        let (ask, asked) = mpsc::channel();
        let (answer, answers) = mpsc::channel();
        let untold_connected = Arc::new(AtomicBool::new(false));
        let (workers_agent, workers_closing, workers_untold) = (agent.clone(), closing.clone(), untold_connected.clone());
        let before: Vec<Weak<()>> = {
            let mut leaving = leaving();
            leaving.retain(|(_, worker)| worker.strong_count() > 0);
            leaving.iter().filter(|(left, _)| *left == agent_uuid).map(|(_, worker)| worker.clone()).collect()
        };
        let alive = Arc::new(());
        let worker = Arc::downgrade(&alive);
        thread::Builder::new()
            .name("feagi-agent".into())
            .spawn(move || {
                let _alive = alive;
                work(&workers_agent, &workers_closing, &workers_untold, &before, &asked, &answer)
            })
            .map_err(|error| AgentError::new_err(error.to_string()))?;
        Ok(Self {
            agent,
            events: Mutex::new(Events {
                ask,
                answers,
                is_asked: false,
            }),
            closing,
            agent_uuid,
            worker,
            untold_connected,
            is_busy: AtomicBool::new(false),
        })
    }

    /// Waits for the next thing to happen, at most `timeout_s`. What happens later comes with a later call
    #[pyo3(signature = (timeout_s=0.0))]
    fn next_event(&self, py: Python<'_>, timeout_s: f64) -> PyResult<PyEvent> {
        let wait = wait_of(timeout_s)?;
        py.detach(|| {
            let mut events = self.events.lock().unwrap_or_else(PoisonError::into_inner);
            let gone = || AgentError::new_err("disconnected");
            if self.closing.load(Ordering::SeqCst) {
                return Err(gone());
            }
            if !events.is_asked {
                events.ask.send(wait).map_err(|_| gone())?;
                events.is_asked = true;
            }
            // A short call still waits for an answer that only takes the time to hand it over
            match events.answers.recv_timeout(wait.max(BUSY_AFTER)) {
                Ok(event) => {
                    events.is_asked = false;
                    if event.kind == "connected" {
                        self.untold_connected.store(false, Ordering::SeqCst);
                    }
                    Ok(event)
                }
                Err(RecvTimeoutError::Timeout) => Ok(PyEvent {
                    kind: "nothing",
                    ..PyEvent::default()
                }),
                Err(RecvTimeoutError::Disconnected) => Err(gone()),
            }
        })
    }

    #[getter]
    fn is_connected(&self, py: Python<'_>) -> PyResult<bool> {
        Ok(self.run_free(py, |agent| agent.is_connected())?.unwrap_or(false))
    }

    fn connect_again(&self, py: Python<'_>) -> PyResult<()> {
        self.run(py, |agent| agent.connect_again())
    }

    /// Leaves the network. A second call does nothing. While an attempt to connect runs, it leaves when that ends
    fn disconnect(&self, py: Python<'_>) {
        self.closing.store(true, Ordering::SeqCst);
        py.detach(|| {
            let start = Instant::now();
            while start.elapsed() < BUSY_AFTER {
                if let Ok(mut held) = self.agent.try_lock() {
                    leave(&mut held);
                    return;
                }
                thread::sleep(Duration::from_micros(100));
            }
            self.remember_worker();
        });
    }

    fn set_motor_rate(&self, py: Python<'_>, motor_rate_hz: Option<f32>) -> PyResult<()> {
        self.run(py, |agent| agent.set_motor_rate(motor_rate_hz))
    }

    /// Lets the brain move the embodiment. Only a person decides this, never the program. Check `changed_motors` first.
    /// Without `stop_without_brain`, motion stays allowed through a pause or a silent brain until the registration
    /// ends, so the embodiment can move again by itself when the brain goes on. With it, a pause or brain loss ends the
    /// permission: call this again. It then returns False until a fast enough brain gets your data frames.
    /// Also returns False while not registered, until `next_event` returned "connected", and while busy.
    fn allow_motion(&self, py: Python<'_>) -> PyResult<bool> {
        let untold = &self.untold_connected;
        Ok(self
            .run_free(py, |agent| !untold.load(Ordering::SeqCst) && agent.allow_motion())?
            .unwrap_or(false))
    }

    /// Places of the motors changed since motion was last allowed, see `changed_motors` of `connected`
    fn changed_motors(&self, py: Python<'_>) -> PyResult<Vec<u16>> {
        self.run(py, |agent| places(agent.changed_motors()))
    }

    /// If the agent no longer tries to connect by itself, as another program has its UUID. `connect_again` tries again
    fn has_stopped_connecting(&self, py: Python<'_>) -> PyResult<bool> {
        Ok(self.run_free(py, |agent| agent.has_stopped_connecting())?.unwrap_or(false))
    }

    fn may_move(&self, py: Python<'_>) -> PyResult<bool> {
        Ok(self.run_free(py, |agent| agent.may_move())?.unwrap_or(false))
    }

    /// Off until called. Calling it ends permission to move. After `after_s` seconds without its brain (0.5 suggested,
    /// at least 0.45), permission ends and movement reads give None. Your program must then stop the embodiment safely,
    /// so keep calling `next_event` and reading; a hung program stops nothing.
    /// ValueRefused for a time out of range (the message names the longest time); AgentError while busy.
    fn stop_without_brain(&self, py: Python<'_>, after_s: f64) -> PyResult<()> {
        let after = time_of(after_s);
        self.run(py, |agent| agent.stop_without_brain(after))?.map_err(value_error)
    }

    /// True if the brain is too slow for the `stop_without_brain` time. False does not prove it is fast enough: it is
    /// also False before its speed is heard, without a stop time, while connecting or busy.
    fn is_brain_too_slow(&self, py: Python<'_>) -> PyResult<bool> {
        Ok(self.run_free(py, |agent| agent.is_brain_too_slow())?.unwrap_or(false))
    }

    /// For rotary motors that take speeds: a channel reads 0 this long after it last fired. 0.2 to 2 seconds, default
    /// 0.5. With a slow brain or a low motor rate it is longer by itself: at least 4 bursts and at least 3 motor data
    /// frames. Works only while your program calls `next_event`; also give the motor its own command timeout.
    /// ValueRefused for another kind of motor, a rotary motor that moves in steps, or a time out of range; AgentError
    /// while busy.
    fn set_rotary_stop_time(&self, py: Python<'_>, unit: usize, time_s: f64) -> PyResult<()> {
        let time = time_of(time_s);
        self.run(py, |agent| agent.set_rotary_stop_time(unit, time))?.map_err(value_error)
    }

    /// What an area of a sensor or motor takes or gives, or None if there is no such area
    fn shape<'py>(&self, py: Python<'py>, unit: usize, area: usize) -> PyResult<Option<Bound<'py, PyDict>>> {
        let shape = self
            .run_free(py, |agent| agent.sensor_shape(unit, area).or_else(|| agent.motor_shape(unit, area)))?
            .flatten();
        let Some(shape) = shape else { return Ok(None) };
        let out = PyDict::new(py);
        match shape {
            ValueShape::Numbers { channels, values, signed } => {
                out.set_item("kind", "numbers")?;
                out.set_item("channels", channels)?;
                out.set_item("values", values.count())?;
                out.set_item("signed", signed)?;
            }
            ValueShape::Servo { channels } => {
                out.set_item("kind", "servo")?;
                out.set_item("channels", channels)?;
            }
            ValueShape::Grid { channels, size } => {
                out.set_item("kind", "grid")?;
                out.set_item("channels", channels)?;
                out.set_item("size", (size[0], size[1], size[2]))?;
            }
            ValueShape::Picture {
                channels,
                width,
                height,
                colours,
            } => {
                out.set_item("kind", "picture")?;
                out.set_item("channels", channels)?;
                out.set_item("width", width)?;
                out.set_item("height", height)?;
                out.set_item("colours", colours as u8)?;
            }
            ValueShape::Pointer { channels } => {
                out.set_item("kind", "pointer")?;
                out.set_item("channels", channels)?;
            }
            ValueShape::Spectrum { channels, columns, phase_steps } => {
                out.set_item("kind", "spectrum")?;
                out.set_item("channels", channels)?;
                out.set_item("columns", columns)?;
                out.set_item("phase_steps", phase_steps)?;
            }
            ValueShape::Pose { channels, width, height, joints } => {
                out.set_item("kind", "pose")?;
                out.set_item("channels", channels)?;
                out.set_item("width", width)?;
                out.set_item("height", height)?;
                out.set_item("joints", joints)?;
            }
            ValueShape::Token { channels, depth } => {
                out.set_item("kind", "token")?;
                out.set_item("channels", channels)?;
                out.set_item("depth", depth)?;
            }
            ValueShape::OnOff { channels } => {
                out.set_item("kind", "on_off")?;
                out.set_item("channels", channels)?;
            }
            ValueShape::MidiNotes { channels, notes } => {
                out.set_item("kind", "midi_notes")?;
                out.set_item("channels", channels)?;
                out.set_item("notes", notes)?;
            }
            ValueShape::MidiControls { channels } => {
                out.set_item("kind", "midi_controls")?;
                out.set_item("channels", channels)?;
            }
            _ => out.set_item("kind", "unknown")?,
        }
        Ok(Some(out))
    }

    fn area_count(&self, py: Python<'_>, unit: usize) -> PyResult<Option<usize>> {
        Ok(self.run_free(py, |agent| agent.area_count(unit))?.flatten())
    }

    fn set_sensor(&self, py: Python<'_>, unit: usize, area: usize, channel: u16, values: Vec<f32>) -> PyResult<()> {
        self.run_free(py, |agent| agent.set_sensor(unit, area, channel, &values))?
            .unwrap_or(Ok(()))
            .map_err(value_error)
    }

    /// `picture` has one byte per width, height and colour: rows from the top, then columns, then colours
    fn set_sensor_picture(&self, py: Python<'_>, unit: usize, area: usize, channel: u16, picture: &[u8]) -> PyResult<()> {
        self.run_free(py, |agent| agent.set_sensor_picture(unit, area, channel, picture))?
            .unwrap_or(Ok(()))
            .map_err(value_error)
    }

    /// `spectrum` has a `(magnitude, phase_step)` for every column of the channel. Magnitude is 0 to 1; values outside
    /// are cut to that. Phase steps count from 0 to `shape(unit, area)["phase_steps"] - 1`. ValueRefused for a
    /// magnitude that is not a number, a wrong length, a phase step out of range, or no such sound sensor or channel.
    /// While the agent is busy connecting to FEAGI, or `send_confirmed` waits in another thread, the values are dropped
    /// without an error: set them again.
    fn set_sensor_spectrum(&self, py: Python<'_>, unit: usize, area: usize, channel: u16, spectrum: Vec<(f32, u32)>) -> PyResult<()> {
        let spectrum: Vec<SpectrumColumn> = spectrum
            .into_iter()
            .map(|(magnitude, phase_step)| SpectrumColumn { magnitude, phase_step })
            .collect();
        self.run_free(py, |agent| agent.set_sensor_spectrum(unit, area, channel, &spectrum))?
            .unwrap_or(Ok(()))
            .map_err(value_error)
    }

    /// The number that stands for a piece of text; your program turns its text into these numbers. They go from 0 to
    /// `2**depth - 2`. Depth is the number of bits the sensor has for a number: `shape(unit, area)["depth"]`, 16 unless
    /// you asked for another in `UnitRequest.sensor("TextInput", depth=...)`. With 16, the largest number is 65534.
    /// ValueRefused for a larger number, or no such text sensor or channel. While the agent is busy connecting to
    /// FEAGI, or `send_confirmed` waits in another thread, the number is dropped without an error: set it again.
    fn set_sensor_token(&self, py: Python<'_>, unit: usize, area: usize, channel: u16, token: u32) -> PyResult<()> {
        self.run_free(py, |agent| agent.set_sensor_token(unit, area, channel, token))?
            .unwrap_or(Ok(()))
            .map_err(value_error)
    }

    /// All channels' pictures, one after another: rows from the top, then columns, then colours. A channel keeps its
    /// last picture, even while the brain is silent; zeros before the first. None if there is no such picture area, or
    /// while busy.
    fn motor_picture<'py>(&self, py: Python<'py>, unit: usize, area: usize) -> PyResult<Option<Bound<'py, PyBytes>>> {
        let picture = self.run_free(py, |agent| agent.motor_picture(unit, area).map(<[u8]>::to_vec))?.flatten();
        Ok(picture.map(|picture| PyBytes::new(py, &picture)))
    }

    /// `(magnitude, phase_step)` of every column, channel by channel. Magnitude is 0 to 1; zeros while the brain is
    /// silent, paused or lost. None if there is no such spectrum area, or while busy.
    fn motor_spectrum(&self, py: Python<'_>, unit: usize, area: usize) -> PyResult<Option<Vec<(f32, u32)>>> {
        Ok(self
            .run_free(py, |agent| {
                agent
                    .motor_spectrum(unit, area)
                    .map(|columns| columns.iter().map(|column| (column.magnitude, column.phase_step)).collect())
            })?
            .flatten())
    }

    /// `(x, y, confidence)` of every joint of a channel, in layer order; each 0 to 1, x and y as parts of the area. A
    /// joint that is None must not move, and no joint may while the answer is None (no command, no permission to move,
    /// a pause, no such channel, or busy). No speed limit applies; limit speed yourself. Without a stop time, a silent
    /// brain leaves the last joints.
    #[allow(clippy::type_complexity)]
    fn read_pose(&self, py: Python<'_>, unit: usize, channel: u16) -> PyResult<Option<Vec<Option<(f32, f32, f32)>>>> {
        Ok(self
            .run_free(py, |agent| {
                agent.read_pose(unit, channel).map(|joints| {
                    joints
                        .iter()
                        .map(|joint| joint.map(|joint| (joint.x, joint.y, joint.confidence)))
                        .collect()
                })
            })?
            .flatten())
    }

    /// The number of the data frame, or None if nothing was sent
    fn send(&self, py: Python<'_>) -> PyResult<Option<u32>> {
        Ok(self.run_free(py, |agent| agent.send())?.flatten())
    }

    #[pyo3(signature = (timeout_s=1.0))]
    fn send_confirmed(&self, py: Python<'_>, timeout_s: f64) -> PyResult<PyEvent> {
        let wait = wait_of(timeout_s)?;
        self.run(py, |agent| {
            let outcome = agent.send_confirmed(wait);
            outcome.map(|report| event_of(agent, AgentEvent::Burst(report)))
        })?
        .map_err(|error| NotConfirmedError::new_err(error.to_string()))
    }

    /// The values of a motor area, or None if it gives nothing now
    fn motor_values<'py>(&self, py: Python<'py>, unit: usize, area: usize) -> PyResult<Option<Bound<'py, PyArray1<f32>>>> {
        let values = self.run_free(py, |agent| agent.motor_values(unit, area).map(<[f32]>::to_vec))?.flatten();
        Ok(values.map(|values| values.into_pyarray(py)))
    }

    /// Which channels of a motor got something in the last burst, or None if it gives nothing now
    fn changed_channels(&self, py: Python<'_>, unit: usize) -> PyResult<Option<Vec<bool>>> {
        Ok(self.run_free(py, |agent| agent.changed_channels(unit).map(<[bool]>::to_vec))?.flatten())
    }

    /// `(unit, step)` of servo units: the part of the range that one full command moves. Goes with the next
    /// registration and takes the place of what was said before
    fn describe_steps(&self, py: Python<'_>, steps: Vec<(u8, f32)>) -> PyResult<()> {
        let mut records = Vec::with_capacity(steps.len());
        for (unit, step) in steps {
            let step = CommandStep::new(step).map_err(|error| ValueRefused::new_err(error.to_string()))?;
            records.push(DescriptionRecord::Unit(UnitDescription {
                unit,
                name: None,
                step: Some(step),
            }));
        }
        self.run(py, |agent| agent.describe(&records).map_err(|error| error.to_string()))?
            .map_err(ValueRefused::new_err)
    }

    /// Where an axis (0, 1, 2) of a pointer is to move to: 0 to 1, or -1 to 1 for angles, or None
    fn read_pointer(&self, py: Python<'_>, unit: usize, channel: u16, axis: u8) -> PyResult<Option<f32>> {
        Ok(self.run_free(py, |agent| agent.read_pointer(unit, channel, axis))?.flatten())
    }

    fn report_pointer_position(&self, py: Python<'_>, unit: usize, channel: u16, axis: u8, position: f32) -> PyResult<()> {
        self.run_free(py, |agent| {
            agent.report_pointer_position(unit, channel, axis, position).map_err(|error| error.to_string())
        })?
        .unwrap_or(Ok(()))
        .map_err(ValueRefused::new_err)
    }

    /// Tells the agent where an axis (0, 1 or 2) of a pointer is, after it was moved by hand or reset. `position` is 0
    /// to 1 for a "SpatialPointer" and -1 to 1 for an "AngularPointer". It is not checked against the embodiment: a
    /// wrong one makes the axis jump. `read_pointer` gives None for this axis until the brain commands it again.
    /// ValueRefused for a position out of range or not a number, or if there is no such pointer, channel or axis.
    /// AgentError while the agent is busy connecting to FEAGI or `send_confirmed` waits in another thread (try again
    /// shortly), and after `disconnect`.
    fn set_pointer_start_position(&self, py: Python<'_>, unit: usize, channel: u16, axis: u8, position: f32) -> PyResult<()> {
        self.run(py, |agent| {
            agent
                .set_pointer_start_position(unit, channel, axis, position)
                .map_err(|error| error.to_string())
        })?
        .map_err(ValueRefused::new_err)
    }

    /// The axis's top speed in ranges per second, or None for the cautious limit. A changed limit ends the move and
    /// forgets the position: report it or set the start position again. The brain has to command it again.
    #[pyo3(signature = (unit, channel, axis, per_second))]
    fn set_pointer_top_speed(&self, py: Python<'_>, unit: usize, channel: u16, axis: u8, per_second: Option<f32>) -> PyResult<()> {
        self.give_pointer_speed_limit(py, unit, channel, axis, speed_limit(per_second))
    }

    /// Leaves the speed to your program. A read gives the whole target at once, and nothing is held as stuck. Your
    /// program must limit speed and force, handle a blocked joint and report positions. A wrong report makes the joint
    /// jump, so leave out failed reads and never let a position wrap from 1 to 0. When reads give None, stop the body
    /// under control and keep holding the load.
    fn set_pointer_speed_by_controller(&self, py: Python<'_>, unit: usize, channel: u16, axis: u8) -> PyResult<()> {
        self.give_pointer_speed_limit(py, unit, channel, axis, SpeedLimit::ByController)
    }

    /// The position a servo has to move to, from 0 to 1, or None
    fn read_servo(&self, py: Python<'_>, unit: usize, channel: u16) -> PyResult<Option<f32>> {
        Ok(self.run_free(py, |agent| agent.read_servo(unit, channel))?.flatten())
    }

    /// The speed the brain asks of a servo, from 0 (stand still) to 1. Your program must apply it; `read_servo` does
    /// not. None if the brain has said none, without permission to move, during a pause or while busy; None never means
    /// full speed. An earlier speed can come back afterwards. Without a stop time, a silent brain leaves the last
    /// speed.
    fn read_servo_speed(&self, py: Python<'_>, unit: usize, channel: u16) -> PyResult<Option<f32>> {
        Ok(self.run_free(py, |agent| agent.read_servo_speed(unit, channel))?.flatten())
    }

    fn report_position(&self, py: Python<'_>, unit: usize, channel: u16, position: f32) -> PyResult<()> {
        self.run_free(py, |agent| {
            agent.report_position(unit, channel, position).map_err(|error| error.to_string())
        })?
        .unwrap_or(Ok(()))
        .map_err(ValueRefused::new_err)
    }

    fn set_start_position(&self, py: Python<'_>, unit: usize, channel: u16, position: f32) -> PyResult<()> {
        self.run(py, |agent| {
            agent.set_start_position(unit, channel, position).map_err(|error| error.to_string())
        })?
        .map_err(ValueRefused::new_err)
    }

    /// The servo's top speed in ranges per second, or None for the cautious limit. A changed limit ends the move and
    /// forgets the position: report it or set the start position again. The brain has to command it again.
    #[pyo3(signature = (unit, channel, per_second))]
    fn set_top_speed(&self, py: Python<'_>, unit: usize, channel: u16, per_second: Option<f32>) -> PyResult<()> {
        self.give_speed_limit(py, unit, channel, speed_limit(per_second))
    }

    /// Leaves the speed to your program. A read gives the whole target at once, and nothing is held as stuck. Your
    /// program must limit speed and force, handle a blocked joint and report positions. A wrong report makes the joint
    /// jump, so leave out failed reads and never let a position wrap from 1 to 0. When reads give None, stop the body
    /// under control and keep holding the load.
    fn set_speed_by_controller(&self, py: Python<'_>, unit: usize, channel: u16) -> PyResult<()> {
        self.give_speed_limit(py, unit, channel, SpeedLimit::ByController)
    }
}

fn speed_limit(per_second: Option<f32>) -> SpeedLimit {
    per_second.map_or(SpeedLimit::Cautious, SpeedLimit::TopSpeed)
}

pub(crate) fn register_module(py: Python<'_>, parent: &Bound<'_, PyModule>) -> PyResult<()> {
    let module = PyModule::new(py, "agent")?;
    module.add_class::<PyAgent>()?;
    module.add_class::<PyUnitRequest>()?;
    module.add_class::<PyEvent>()?;
    module.add("AgentError", py.get_type::<AgentError>())?;
    module.add("NotConfirmedError", py.get_type::<NotConfirmedError>())?;
    module.add("UnitRequestError", py.get_type::<UnitRequestError>())?;
    module.add("ValueRefused", py.get_type::<ValueRefused>())?;
    parent.add_submodule(&module)?;
    py.import("sys")?
        .getattr("modules")?
        .set_item("feagi_rust_py_libs.agent", &module)?;
    Ok(())
}
