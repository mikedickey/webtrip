//! Portable audio processing and shared parameter state.
//!
//! Dependency rules: `audio` never imports `network` (and vice versa); both may
//! use `stream`. Nothing here may depend on `web-sys` or `js-sys`.

pub(crate) mod dsp;
/// Linear amplitude ↔ dB conversions and the ranges of the amplitude controls and meters.
pub mod level;
pub mod mixer;
/// Atomic level, gain and meter state shared between the control and audio threads.
pub mod params;
/// The per-callback processor that feeds a [`mixer::MixEngine`] from the network buffers and publishes meters.
pub mod processor;

pub use params::{AudioParams, AudioParamsHandle};
pub use processor::AudioProcessor;
