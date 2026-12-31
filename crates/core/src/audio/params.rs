use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
#[cfg(feature = "wasm")]
use wasm_bindgen::prelude::*;

use crate::audio::level::{fader_max, input_gain_max};
use crate::limits::MAX_DEVICE_CHANNELS;

/// Load an `f32` stored as its bits in an `AtomicU32`.
#[inline]
pub(crate) fn load_f32(atomic: &AtomicU32) -> f32 {
    f32::from_bits(atomic.load(Ordering::Relaxed))
}

/// Store an `f32` as its bits in an `AtomicU32`.
#[inline]
pub(crate) fn store_f32(atomic: &AtomicU32, value: f32) {
    atomic.store(value.to_bits(), Ordering::Relaxed);
}

/// A level or mix setter was given a value that is not a finite number ≥ 0.
///
/// In JavaScript the setter throws an `Error` with this message.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct InvalidAmplitude {
    /// The rejected value.
    pub value: f32,
}

impl std::fmt::Display for InvalidAmplitude {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "a level or mix must be a finite value >= 0, got {}", self.value)
    }
}

impl std::error::Error for InvalidAmplitude {}

#[cfg(feature = "wasm")]
impl From<InvalidAmplitude> for JsValue {
    fn from(error: InvalidAmplitude) -> Self {
        JsError::new(&error.to_string()).into()
    }
}

/// Store `value` in `atomic` if it is a finite number ≥ 0, clamped to `max`.
fn set_amplitude(atomic: &AtomicU32, value: f32, max: f32) -> Result<(), InvalidAmplitude> {
    if !value.is_finite() || value < 0.0 {
        return Err(InvalidAmplitude { value });
    }
    store_f32(atomic, value.min(max));
    Ok(())
}

/// One channel's level meter, shared between the audio thread, which advances
/// it each callback, and any thread that reads or resets it.
///
/// Zero-initialized: a [`Default`] meter reads silence, with no clip.
#[derive(Default)]
pub(crate) struct SharedMeter {
    /// The bar: sample peak with fall-back ballistics, linear `f32` bits.
    pub(crate) level: AtomicU32,
    /// The peak hold, linear `f32` bits.
    pub(crate) peak: AtomicU32,
    /// Device frames left before the peak hold starts to fall.
    pub(crate) hold_frames: AtomicU32,
    /// Set by [`reset`](Self::reset); the audio thread clears it and drops its
    /// own copy of the peak hold. Without it, a reset landing between the audio
    /// thread's read and write of the meter would be overwritten with the old
    /// peak.
    pub(crate) peak_reset: AtomicBool,
    /// Latched when a sample reaches full scale; cleared only by
    /// [`reset`](Self::reset).
    pub(crate) clipped: AtomicBool,
}

impl SharedMeter {
    /// Clear the peak hold and clip indicator.
    ///
    /// Zeroes the hold now (so it reads clear even while audio is stopped) and
    /// raises a flag the audio thread honours on its next callback. If a
    /// callback was mid-update and writes the old peak back after the zeroing,
    /// the flag makes the next callback clear it, so a stale peak is shown for
    /// at most one callback.
    fn reset(&self) {
        self.peak_reset.store(true, Ordering::Release);
        store_f32(&self.peak, 0.0);
        self.hold_frames.store(0, Ordering::Relaxed);
        self.clipped.store(false, Ordering::Relaxed);
    }

    /// Return to silence, bar included. For the audio thread, when the channel
    /// goes away.
    pub(crate) fn clear(&self) {
        self.reset();
        store_f32(&self.level, 0.0);
    }

    fn level(&self) -> f32 {
        load_f32(&self.level)
    }

    fn peak(&self) -> f32 {
        load_f32(&self.peak)
    }

    fn clipped(&self) -> bool {
        self.clipped.load(Ordering::Relaxed)
    }
}

/// The meters of one device stream, one per channel.
///
/// The audio thread keeps every meter at `count` and past it cleared, so
/// readings over the whole array are readings over the stream.
#[derive(Default)]
pub(crate) struct StreamMeters {
    /// The stream's channel count in the latest callback; 0 before the first.
    pub(crate) count: AtomicU32,
    pub(crate) channels: [SharedMeter; MAX_DEVICE_CHANNELS as usize],
}

impl StreamMeters {
    fn channel(&self, channel: u32) -> Option<&SharedMeter> {
        self.channels.get(channel as usize)
    }

    /// The highest `reading` of any channel.
    fn loudest(&self, reading: fn(&SharedMeter) -> f32) -> f32 {
        self.channels.iter().map(reading).fold(0.0, f32::max)
    }

    fn reset(&self) {
        self.channels.iter().for_each(SharedMeter::reset);
    }
}

/// Controls and meters shared between the control thread and the audio thread.
///
/// Every field is an atomic, so any thread may call any method at any time.
/// The control side sets the gain, volume and monitor mix; the
/// [`AudioProcessor`](crate::audio::processor::AudioProcessor) reads them each
/// callback and writes the input and output meters and callback count back.
///
/// Every amplitude, control or meter, is an `f32` linear value (0.0 is silence,
/// 1.0 is unity, i.e. 0 dB or 0 dBFS), stored as its bits in an `AtomicU32`.
/// Convert to and from dB with [`level`](crate::audio::level). The monitor mix
/// is stored the same way, but is a balance from 0.0 to 1.0, not an amplitude.
/// See `docs/audio-levels.md` for the standard these follow.
///
/// In Rust, create one with [`Default`] (unity gain, unity output, all-remote mix)
/// and give the processor a `&'static` to it, e.g. `Box::leak(Box::default())`,
/// or call [`create_audio_params`], which does that and returns an
/// [`AudioParamsHandle`]. JavaScript callers get the handle from
/// `createAudioParams()` and use its methods, which mirror these. The JavaScript
/// class named `AudioParams` is that handle, not this struct, which has no
/// JavaScript binding.
pub struct AudioParams {
    /// Input gain, linear.
    pub(crate) input_gain: AtomicU32,
    /// When true, the capture path is zeroed after metering: silent frames
    /// still go to the network, and local meters keep reading the input.
    pub(crate) input_muted: AtomicBool,
    /// Output volume, linear; scales the mix of peer stream and monitor.
    pub(crate) output_volume: AtomicU32,
    /// Monitor mix: 0.0 is all remote, 1.0 is all local (hear only yourself).
    pub(crate) monitor_mix: AtomicU32,
    /// Meters of the capture, after input gain and any mixdown to fewer send
    /// channels, before input mute.
    pub(crate) input_meters: StreamMeters,
    /// Meters of the mix sent to the output device, after the monitor mix and output volume.
    pub(crate) output_meters: StreamMeters,
    /// Total number of audio callbacks (process() calls)
    pub(crate) callback_count: AtomicU64,
}

impl Default for AudioParams {
    fn default() -> Self {
        Self {
            input_gain: AtomicU32::new(1.0f32.to_bits()),
            input_muted: AtomicBool::new(false),
            output_volume: AtomicU32::new(1.0f32.to_bits()),
            monitor_mix: AtomicU32::new(0.0f32.to_bits()),
            input_meters: StreamMeters::default(),
            output_meters: StreamMeters::default(),
            callback_count: AtomicU64::new(0),
        }
    }
}

/// A handle to an [`AudioParams`] that lives for the rest of the program.
///
/// Exported to JavaScript and TypeScript as the class `AudioParams` (the Rust
/// struct of that name is not exported), so `new WebTripSession(params)` takes
/// "an `AudioParams`" there and an `AudioParamsHandle` here.
///
/// [`create_audio_params`] (`createAudioParams()` in JavaScript) returns one.
/// Pass it to `new WebTripSession(..)`, and read and write the parameters
/// through its methods, which mirror [`AudioParams`]'s. The parameters are
/// never freed, so a handle, and every copy of it, stays valid: JavaScript's
/// `free()` releases only the handle object.
#[cfg_attr(feature = "wasm", wasm_bindgen(js_name = AudioParams))]
#[derive(Clone, Copy)]
pub struct AudioParamsHandle {
    params: &'static AudioParams,
}

impl AudioParamsHandle {
    /// A handle to `params`.
    pub fn new(params: &'static AudioParams) -> Self {
        Self { params }
    }

    /// The parameters themselves, as an
    /// [`AudioProcessor`](crate::audio::processor::AudioProcessor) takes them.
    pub fn get(self) -> &'static AudioParams {
        self.params
    }
}

/// Defines each [`AudioParams`] method once and, from the same definition, the
/// JavaScript method of the same name on [`AudioParamsHandle`] that forwards to
/// it. A new parameter, or a changed doc range, is edited here and nowhere else.
macro_rules! audio_param_methods {
    ($(
        $(#[$doc:meta])*
        $js_name:ident => fn $name:ident($self_:ident $(, $arg:ident: $ty:ty)*) $(-> $ret:ty)? $body:block
    )*) => {
        impl AudioParams {
            $(
                $(#[$doc])*
                pub fn $name(&$self_ $(, $arg: $ty)*) $(-> $ret)? $body
            )*
        }

        /// The JavaScript surface of the handle: each method is the
        /// [`AudioParams`] method of the same name.
        #[cfg(feature = "wasm")]
        #[wasm_bindgen(js_class = "AudioParams")]
        impl AudioParamsHandle {
            $(
                $(#[$doc])*
                #[wasm_bindgen(js_name = $js_name)]
                pub fn $name(&self $(, $arg: $ty)*) $(-> $ret)? {
                    self.params.$name($($arg),*)
                }
            )*
        }
    };
}

audio_param_methods! {
    /// Set the input gain: a linear multiplier, 0.0 (mute) up to +24 dB
    /// (about 15.85). Larger values are clamped to the maximum.
    ///
    /// # Errors
    ///
    /// [`InvalidAmplitude`] (a thrown `Error` in JavaScript) when `gain` is
    /// negative, NaN or infinite; the setting is left unchanged.
    setInputGain => fn set_input_gain(self, gain: f32) -> Result<(), InvalidAmplitude> {
        set_amplitude(&self.input_gain, gain, input_gain_max())
    }

    /// Get the input gain (linear).
    getInputGain => fn get_input_gain(self) -> f32 {
        load_f32(&self.input_gain)
    }

    /// Mute or unmute the capture path after metering.
    ///
    /// While muted, the engine still applies input gain and updates the input
    /// meters, then sends silent frames (and silences the local monitor of the
    /// capture) so the hub connection and timing stay intact. The trim setting
    /// in [`set_input_gain`](Self::set_input_gain) is left unchanged.
    setInputMuted => fn set_input_muted(self, muted: bool) {
        self.input_muted.store(muted, Ordering::Relaxed);
    }

    /// Whether the capture path is muted after metering.
    getInputMuted => fn get_input_muted(self) -> bool {
        self.input_muted.load(Ordering::Relaxed)
    }

    /// Set the output volume: a linear multiplier, 0.0 (silent) up to +6 dB
    /// (about 1.995). Larger values are clamped to the maximum.
    ///
    /// # Errors
    ///
    /// [`InvalidAmplitude`] (a thrown `Error` in JavaScript) when `volume` is
    /// negative, NaN or infinite; the setting is left unchanged.
    setOutputVolume => fn set_output_volume(self, volume: f32) -> Result<(), InvalidAmplitude> {
        set_amplitude(&self.output_volume, volume, fader_max())
    }

    /// Get the output volume (linear).
    getOutputVolume => fn get_output_volume(self) -> f32 {
        load_f32(&self.output_volume)
    }

    /// Set the monitor mix: the balance between the peer stream (remote) and
    /// your own capture (local), from 0.0 (all remote) to 1.0 (all local). The
    /// curve is equal-power, so 0.5 is an equal split and loudness stays about
    /// even in between. The output volume scales the result. Values above 1.0
    /// are clamped to it.
    ///
    /// # Errors
    ///
    /// [`InvalidAmplitude`] (a thrown `Error` in JavaScript) when `mix` is
    /// negative, NaN or infinite; the setting is left unchanged.
    setMonitorMix => fn set_monitor_mix(self, mix: f32) -> Result<(), InvalidAmplitude> {
        set_amplitude(&self.monitor_mix, mix, 1.0)
    }

    /// Get the monitor mix, from 0.0 (all remote) to 1.0 (all local).
    getMonitorMix => fn get_monitor_mix(self) -> f32 {
        load_f32(&self.monitor_mix)
    }

    /// How many channels the input meter covers in the latest audio callback,
    /// or 0 before the first: the capture's channel count, or the send channel
    /// count when that is lower, so a stereo capture sent as mono is one channel
    /// at the level of the mix. It can change when the audio device or the
    /// connection does.
    getInputMeterChannels => fn get_input_meter_channels(self) -> u32 {
        self.input_meters.count.load(Ordering::Relaxed)
    }

    /// The bar level of one input channel, counted from 0: the sample peak
    /// after input gain and any mixdown to fewer send channels, rising
    /// instantly and falling back at a fixed rate. Linear; may exceed 1.0. A
    /// channel past the meter's last reads 0.0.
    getInputChannelLevel => fn get_input_channel_level(self, channel: u32) -> f32 {
        self.input_meters.channel(channel).map_or(0.0, SharedMeter::level)
    }

    /// The peak hold of one input channel, counted from 0: the highest recent
    /// level, held about 1.5 s before it falls. Linear; may exceed 1.0. A
    /// channel past the meter's last reads 0.0.
    getInputChannelPeak => fn get_input_channel_peak(self, channel: u32) -> f32 {
        self.input_meters.channel(channel).map_or(0.0, SharedMeter::peak)
    }

    /// Whether a sample of one input channel, counted from 0, has reached full
    /// scale (1.0) since the last [`reset_input_peak`](Self::reset_input_peak).
    /// False for a channel past the meter's last.
    getInputChannelClipped => fn get_input_channel_clipped(self, channel: u32) -> bool {
        self.input_meters.channel(channel).is_some_and(SharedMeter::clipped)
    }

    /// The loudest channel's
    /// [`get_input_channel_level`](Self::get_input_channel_level).
    getInputLevel => fn get_input_level(self) -> f32 {
        self.input_meters.loudest(SharedMeter::level)
    }

    /// The highest channel's
    /// [`get_input_channel_peak`](Self::get_input_channel_peak).
    getInputPeak => fn get_input_peak(self) -> f32 {
        self.input_meters.loudest(SharedMeter::peak)
    }

    /// Whether any channel's
    /// [`get_input_channel_clipped`](Self::get_input_channel_clipped) is set.
    getInputClipped => fn get_input_clipped(self) -> bool {
        self.input_meters.channels.iter().any(SharedMeter::clipped)
    }

    /// Clear the peak hold and clip indicator of every input channel. Takes
    /// effect at once, even while audio is stopped.
    resetInputPeak => fn reset_input_peak(self) {
        self.input_meters.reset();
    }

    /// How many channels the output meter covers: the output's channel count in
    /// the latest audio callback, or 0 before the first. It can change when the
    /// audio device does.
    getOutputMeterChannels => fn get_output_meter_channels(self) -> u32 {
        self.output_meters.count.load(Ordering::Relaxed)
    }

    /// The bar level of one output channel, counted from 0: the sample peak of
    /// the mix sent to the output device (peer stream and monitor, after the
    /// monitor mix and output volume), rising instantly and falling back at a
    /// fixed rate. Linear; may exceed 1.0. A channel the output doesn't have
    /// reads 0.0.
    getOutputChannelLevel => fn get_output_channel_level(self, channel: u32) -> f32 {
        self.output_meters.channel(channel).map_or(0.0, SharedMeter::level)
    }

    /// The peak hold of one output channel, counted from 0: the highest recent
    /// level, held about 1.5 s before it falls. Linear; may exceed 1.0. A
    /// channel the output doesn't have reads 0.0.
    getOutputChannelPeak => fn get_output_channel_peak(self, channel: u32) -> f32 {
        self.output_meters.channel(channel).map_or(0.0, SharedMeter::peak)
    }

    /// Whether a sample of one output channel, counted from 0, has reached full
    /// scale (1.0) since the last [`reset_output_peak`](Self::reset_output_peak).
    /// False for a channel the output doesn't have.
    getOutputChannelClipped => fn get_output_channel_clipped(self, channel: u32) -> bool {
        self.output_meters.channel(channel).is_some_and(SharedMeter::clipped)
    }

    /// The loudest channel's
    /// [`get_output_channel_level`](Self::get_output_channel_level).
    getOutputLevel => fn get_output_level(self) -> f32 {
        self.output_meters.loudest(SharedMeter::level)
    }

    /// The highest channel's
    /// [`get_output_channel_peak`](Self::get_output_channel_peak).
    getOutputPeak => fn get_output_peak(self) -> f32 {
        self.output_meters.loudest(SharedMeter::peak)
    }

    /// Whether any channel's
    /// [`get_output_channel_clipped`](Self::get_output_channel_clipped) is set.
    getOutputClipped => fn get_output_clipped(self) -> bool {
        self.output_meters.channels.iter().any(SharedMeter::clipped)
    }

    /// Clear the peak hold and clip indicator of every output channel. Takes
    /// effect at once, even while audio is stopped.
    resetOutputPeak => fn reset_output_peak(self) {
        self.output_meters.reset();
    }

    /// Get the total number of audio callbacks processed so far
    getCallbackCount => fn get_callback_count(self) -> u64 {
        self.callback_count.load(Ordering::Relaxed)
    }
}

/// Create a new set of shared audio controls and meters that is never freed,
/// and return a handle to it.
///
/// Pass the handle to `new WebTripSession(...)`. Create it once per page (or
/// audio engine): sessions may share it, and because the parameters are never
/// freed the handle stays valid on every thread that holds it.
#[cfg_attr(feature = "wasm", wasm_bindgen(js_name = createAudioParams))]
pub fn create_audio_params() -> AudioParamsHandle {
    AudioParamsHandle::new(Box::leak(Box::default()))
}

// ==============================================================================
// Tests
// ==============================================================================
//
// Run on the native target via `npm run test`.
#[cfg(test)]
mod tests {
    use super::*;

    /// Every amplitude setter, at both sides of each boundary: 0.0 and the
    /// maximum are stored exactly, values past the maximum clamp to it, and
    /// negative, NaN and infinite values are refused without changing the
    /// setting.
    #[test]
    fn amplitude_setters_accept_clamp_and_reject_at_their_boundaries() {
        type Setter = fn(&AudioParams, f32) -> Result<(), InvalidAmplitude>;
        type Getter = fn(&AudioParams) -> f32;
        let controls: [(&str, Setter, Getter, f32); 3] = [
            ("input gain", AudioParams::set_input_gain, AudioParams::get_input_gain, input_gain_max()),
            ("output volume", AudioParams::set_output_volume, AudioParams::get_output_volume, fader_max()),
            ("monitor mix", AudioParams::set_monitor_mix, AudioParams::get_monitor_mix, 1.0),
        ];
        for (name, set, get, max) in controls {
            let p = AudioParams::default();
            for value in [0.0, 0.5, max] {
                set(&p, value).unwrap();
                assert_eq!(get(&p), value, "{name} {value}");
            }
            set(&p, max * 1.01).unwrap();
            assert_eq!(get(&p), max, "{name} above its maximum");
            set(&p, 0.25).unwrap();
            for bad in [-1e-6, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
                assert!(set(&p, bad).is_err(), "{name} accepted {bad}");
                assert_eq!(get(&p), 0.25, "{name} changed on a refused {bad}");
            }
        }
    }
}
