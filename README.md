# feagi-rust-py-libs

High-performance Rust-powered Python libraries for FEAGI data processing, sensorimotor encoding, and agent communication.

Built with [PyO3](https://github.com/PyO3/pyo3) and [Maturin](https://github.com/PyO3/maturin), this package provides Python bindings to FEAGI's core Rust libraries.

## Features

- **Data Processing**: Fast processing of sensory data to and from neuronal forms
- **Sensorimotor System**: Efficient encoding/decoding for vision, text, and motor control
- **Agent**: connects a program to FEAGI over `feagi-core`'s agent library (`feagi_rust_py_libs.agent`)
- **Data Structures**: Core genomic and neuron voxel data structures
- **Serialization**: Efficient serialization/deserialization for FEAGI protocols

## Installation

### From PyPI (recommended)

Pre-built wheels are published for Linux, Windows, and macOS (x86_64 and aarch64). Prefer this so you do not need a Rust toolchain:

```bash
pip install feagi-rust-py-libs
```

### From TestPyPI (staging)

```bash
pip install --index-url https://test.pypi.org/simple/ --extra-index-url https://pypi.org/simple/ feagi-rust-py-libs
```

### Building from source

If pip falls back to building from source (e.g. no wheel for your platform), you need **Rust 1.99 or newer**, which `feagi-core` requires.

- Check version: `rustc --version` and `cargo --version`
- Install or upgrade: <https://rustup.rs/> then `rustup update stable`
- Then: `pip install feagi-rust-py-libs`

## Usage

This library is primarily used by the FEAGI Python SDK and agent applications. Most Python classes are named after their Rust counterparts, with internal wrapper classes prefixed with "Py".

## Agent

`feagi_rust_py_libs.agent` is a thin layer over the agent library of `feagi-core`. A program asks for its
sensors and motors with `UnitRequest`, then loops:

```python
from feagi_rust_py_libs import agent

body = agent.Agent("name", "127.0.0.1", 7446, [
    agent.UnitRequest.sensor("Proximity"),
    agent.UnitRequest.motor("PositionalServo"),
], agent_uuid=agent_uuid)              # make it once with str(uuid.uuid4()), then keep it
while running:
    event = body.next_event(0.02)      # "nothing", "connected", "not_connected", "burst", "paused", "lost"
    body.set_sensor(0, 0, 0, [0.5])    # unit, area, channel, values
    body.send()
    target = body.read_servo(1, 0)     # None until the brain commands it
```

Nothing moves by itself. Motor reads give `None` until the brain commands a value, and the body moves only
after `allow_motion()`, which a person decides. Without `stop_without_brain`, once allowed, it stays allowed
through a pause or a silent FEAGI, and the body can move again by itself when FEAGI goes on. After a new
"connected", call `allow_motion()` again.

FEAGI keeps an agent's areas by its `agent_uuid`, so run only one agent with each. Ask for all your sensors
and motors every time: with automatic area creation on, one of the agent's that is left out, or asked for
under another kind or group, is deleted with its wiring. Before you call `allow_motion()`, check
`changed_motors` of the "connected" event: the places in your list of the motors changed since motion was
last allowed. An empty list does not mean the brain or its wiring is the same. `allow_motion()` returns
`False` until `next_event` has returned "connected".

## Percentage coder functions

`connector_core` exposes feagi-sensorimotor's percentage coder interface:
`percentage_coding_variant`, `decode_percentage_from_z_indexes`, `encode_percentage_to_z_indexes`,
`target_to_z_bin` and `validate_physical_range` (`from feagi_rust_py_libs import connector_core`).
A unit is passed as the agent registration JSON carries it: the section key
(`output_units_and_decoder_properties` or `input_units_and_encoder_properties`), the unit key
(for example `PositionalServo`) and the unit definition object as a JSON string. Rust derives the
unit's cortical IDs, reads the IO flag and selects the coding with `PercentageCodingVariant::from_io_flag`;
Python never chooses a variant. `area_index` picks the cortical area of the unit (default 0). Failures raise
`ValueError` with the Rust message; there are no defaults or fallbacks.

Tests: unit tests in `src/feagi_connector_core/percentage_coding.rs` (`cargo test --lib percentage_coding`);
Python tests in `tests/test_percentage_coding.py` (run `pytest` after `maturin develop`).

## Build against local feagi-core

1. Add to `.cargo/config.toml`, with the path to your checkout, and don't commit it:

   ```toml
   [patch.crates-io]
   feagi = { path = "../feagi-core" }
   ```
2. Build with maturin (`pyproject.toml` uses it as the build backend): `maturin build --release` makes a
   wheel in `target/wheels/`; `maturin develop` installs into the active venv (used by `pytest`).

## Documentation

For detailed information about the wrapped types and functions:
- Genomic Structures
- IO Data Processing
- [Neuron Voxel Data](src/neuron_data/README.md)
- Agent Communication

## Related Projects

- [FEAGI Python SDK](https://github.com/Neuraville/FEAGI-2.0/tree/main/feagi-python-sdk)
- [FEAGI Core (Rust)](https://github.com/Neuraville/FEAGI-2.0/tree/main/feagi-core)

## License

Apache-2.0






