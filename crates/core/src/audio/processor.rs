use std::sync::atomic::Ordering;

use crate::audio::mixer::{ensure_len, DeviceIn, DeviceOut, MixControls, MixEngine, MixError, MixIo, MixLayout, NetIn, NetOut, SimpleMixer};
use crate::audio::level::db_to_amplitude;
use crate::audio::params::{load_f32, store_f32, AudioParams, SharedMeter, StreamMeters};
use crate::limits::{wire_frames_per_callback, MAX_DEVICE_CHANNELS, MAX_WIRE_CHANNELS, RENDER_QUANTUM_FRAMES, WIRE_SAMPLE_RATE};
use crate::stream::regulator::Regulator;
use crate::stream::ring_buffer::RingBuffer;
use crate::stream::shared_ptr::SharedPtr;

/// How long the meter's peak hold stays put before it falls, in seconds.
const PEAK_HOLD_SECS: f32 = 1.5;
/// How fast the meter bar, and the peak hold once it expires, fall back, in
/// dB per second (a typical DAW/PPM release).
const METER_FALL_DB_PER_SEC: f32 = 20.0;
/// Readings below this (−120 dBFS) are flushed to exact silence, so a falling
/// meter never decays into subnormal floats.
const METER_FLOOR: f32 = 1e-6;
/// Readings stop here (+60 dBFS), far above any real signal. A peer's 32-bit
/// float audio can carry infinite or absurdly large samples; unbounded, those
/// would hold the meter up forever, since infinity never decays.
const METER_CEILING: f32 = 1e3;

// ==============================================================================
// Meter ballistics — pure, in linear amplitude, timed in device frames so the
// rates do not depend on the callback size.
// ==============================================================================

/// A level meter's state between callbacks: what [`AudioParams`] publishes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Meter {
    /// The bar: rises instantly, falls at [`METER_FALL_DB_PER_SEC`].
    pub(crate) level: f32,
    /// The peak hold: the highest level, held [`PEAK_HOLD_SECS`], then falling.
    pub(crate) peak: f32,
    /// Device frames left before `peak` starts to fall.
    pub(crate) hold_frames: u32,
}

impl Meter {
    /// The state after a callback of `frames` frames at `device_rate` Hz whose
    /// sample peak was `block_peak`.
    pub(crate) fn update(self, block_peak: f32, frames: usize, device_rate: u32) -> Self {
        let block_peak = block_peak.min(METER_CEILING);
        let fall = db_to_amplitude(-METER_FALL_DB_PER_SEC * frames as f32 / device_rate as f32);
        let flush = |v: f32| if v < METER_FLOOR { 0.0 } else { v };
        let level = flush(block_peak.max(self.level * fall));
        // The marker never sits below the bar: after a reset clears `peak` but
        // not `level`, the new peak is the bar itself, not the quieter block.
        let (peak, hold_frames) = if block_peak >= self.peak {
            (block_peak.max(level), (PEAK_HOLD_SECS * device_rate as f32) as u32)
        } else if self.hold_frames > 0 {
            (self.peak, self.hold_frames.saturating_sub(frames as u32))
        } else {
            (flush(self.peak * fall), 0)
        };
        Self { level, peak, hold_frames }
    }
}

// ==============================================================================
// AudioProcessor — pointer work and atomics around a `MixEngine`
// ==============================================================================

/// Core audio processor for real-time audio processing.
///
/// Owns every pointer and atomic (ring, regulator, `AudioParams`); the mixing
/// itself lives behind [`MixEngine`], which sees only plain slices.
pub struct AudioProcessor {
    params: &'static AudioParams,
    /// Ring buffer for sending local audio to the network.
    /// Null when no network is attached; reached via its `&self` API through [`SharedPtr::as_ref`].
    local_to_network_buffer: SharedPtr<RingBuffer>,
    /// Jitter buffer for receiving audio from the network.
    /// Null when no network is attached; reached via its `&self` SPSC API through [`SharedPtr::as_ref`].
    network_to_local_buffer: SharedPtr<Regulator>,
    mixer: Box<dyn MixEngine>,
    /// The regulator's output (peer audio at the wire's channel count), before
    /// mapping to the output device's channel count. Preallocated at
    /// `max_callback_frames * MAX_WIRE_CHANNELS`: a callback never exceeds it,
    /// so the render thread never resizes.
    remote_interleaved: Vec<f32>,
    /// Staging for the mixer's network output (the capture conformed to the
    /// session's fixed wire channel count), written to the ring afterwards.
    /// Same preallocation as `remote_interleaved`.
    wire_staging: Vec<f32>,
    device_rate: u32,
    wire_rate: u32,
}

impl AudioProcessor {
    /// Create a processor with no network attached: capture is metered and
    /// monitored, nothing is sent or received.
    pub fn new(params: &'static AudioParams) -> Self {
        // No network streams, so the rates never convert anything.
        Self::with_network(
            params,
            SharedPtr::null(),
            SharedPtr::null(),
            RENDER_QUANTUM_FRAMES,
            WIRE_SAMPLE_RATE,
            WIRE_SAMPLE_RATE,
        )
        .expect("equal rates always build")
    }

    /// Create a processor attached to a connection's buffers. Call during
    /// setup, off the audio thread: this is where every scratch buffer is
    /// allocated.
    ///
    /// - `params`: the shared controls and meters. A native host can make the
    ///   `&'static` with `Box::leak(Box::default())`, once per audio engine.
    /// - `local_to_network_buffer`: the send ring this processor writes
    ///   captured audio into, or [`SharedPtr::null`] to send nothing.
    /// - `network_to_local_buffer`: the regulator this processor pops peer
    ///   audio from, or [`SharedPtr::null`] to receive nothing.
    /// - `max_callback_frames`: the most frames any [`process`](Self::process)
    ///   call will carry. When the two rates differ, every call must carry
    ///   exactly this many frames (the resampler runs in fixed chunks).
    /// - `device_rate` / `wire_rate`: the audio device's actual rate and the
    ///   rate network streams (and the regulator) run at, in Hz. When they
    ///   differ the mixer converts both directions; the regulator only ever
    ///   sees wire frames.
    ///
    /// Both buffers must outlive the processor.
    ///
    /// # Errors
    ///
    /// - [`MixError::UnsupportedRates`]: the rates cannot be converted
    ///   between (a zero rate, or a device rate outside
    ///   [`MIN_DEVICE_SAMPLE_RATE`](crate::limits::MIN_DEVICE_SAMPLE_RATE)`..=`[`MAX_DEVICE_SAMPLE_RATE`](crate::limits::MAX_DEVICE_SAMPLE_RATE)).
    /// - [`MixError::EmptyLayout`]: `max_callback_frames` is zero.
    /// - [`MixError::RegulatorCapacity`]: the regulator's
    ///   [`callback_capacity`](Regulator::callback_capacity) is below the wire
    ///   frames one callback can need (see
    ///   [`wire_frames_per_callback`]).
    /// - [`MixError::RegulatorRate`]: the regulator's sample rate is not
    ///   `wire_rate`.
    pub fn with_network(
        params: &'static AudioParams,
        local_to_network_buffer: SharedPtr<RingBuffer>,
        network_to_local_buffer: SharedPtr<Regulator>,
        max_callback_frames: usize,
        device_rate: u32,
        wire_rate: u32,
    ) -> Result<Self, MixError> {
        // Validate the rates first: everything below divides by or sizes from
        // them (a 0 Hz device would divide by zero), so an unsupported rate must
        // surface as `Err`, not a panic.
        // Device-width scratch is sized from the device ceiling so a wide
        // interface never `resize`s on the render thread.
        let mut mixer = SimpleMixer::new();
        mixer.prepare(&MixLayout {
            max_frames: max_callback_frames,
            max_device_channels: MAX_DEVICE_CHANNELS as usize,
            device_rate,
            wire_rate,
        })?;
        let max_wire_frames = wire_frames_per_callback(max_callback_frames, device_rate, wire_rate);
        // The regulator's FIFO capacity and this callback ceiling are set
        // independently; a regulator smaller than the callbacks it serves
        // returns 0 from every pop (silent peer, nothing logged). Setup is off
        // the render thread, so fail loudly here instead.
        if let Some(regulator) = network_to_local_buffer.as_ref() {
            if regulator.callback_capacity() < max_wire_frames {
                return Err(MixError::RegulatorCapacity { capacity: regulator.callback_capacity(), needed: max_wire_frames });
            }
            if regulator.sample_rate() != wire_rate {
                return Err(MixError::RegulatorRate { regulator_rate: regulator.sample_rate(), wire_rate });
            }
        }
        let wire_scratch_len = max_wire_frames * MAX_WIRE_CHANNELS as usize;
        Ok(Self {
            params,
            local_to_network_buffer,
            network_to_local_buffer,
            mixer: Box::new(mixer),
            remote_interleaved: vec![0.0; wire_scratch_len],
            wire_staging: vec![0.0; wire_scratch_len],
            device_rate,
            wire_rate,
        })
    }

    /// Run one audio callback: apply input gain, meter the capture, optionally
    /// mute it, write the (possibly silent) capture to the send ring, pop peer
    /// audio from the regulator, mix peer and monitor into `output`, and
    /// publish the input and output meters to [`AudioParams`].
    ///
    /// Call from the audio thread only (it is the regulator's consumer and
    /// the ring's producer). Real-time safe while each call stays within
    /// `max_callback_frames`.
    ///
    /// `input` is planar across `in_channels` input channels: `input[ch *
    /// frames + frame]`, `frames == input.len() / in_channels`. `output` is
    /// planar across `out_channels` output channels: `output[ch * frames +
    /// frame]`, `frames * out_channels` samples long.
    ///
    /// `now_ms` is the host's clock for this callback, handed to
    /// [`Regulator::pop_frames_at`]; the processor itself never reads a clock.
    /// It must be the same clock and epoch the receive path passes to
    /// [`Regulator::push_at`], or the jitter statistics are meaningless.
    ///
    /// Always returns `true` (the value an AudioWorklet `process()` returns
    /// to keep running).
    pub fn process(&mut self, input: &[f32], in_channels: usize, output: &mut [f32], out_channels: usize, now_ms: f64) -> bool {
        let in_channels = in_channels.max(1);
        let out_channels = out_channels.max(1);
        let frames = input.len() / in_channels;

        // Increment callback counter for stats tracking
        self.params.callback_count.fetch_add(1, Ordering::Relaxed);

        // The width is fixed when the ring is attached, so the meter reads the
        // same before, during and after streaming. With no ring nothing is
        // sent, and the capture is metered at its own width.
        let send_channels = self.local_to_network_buffer.as_ref().map_or(in_channels, |ring| ring.wire_channels());
        let controls = MixControls {
            input_gain: load_f32(&self.params.input_gain),
            input_muted: self.params.get_input_muted(),
            send_channels,
            monitor_mix: load_f32(&self.params.monitor_mix),
            output_volume: load_f32(&self.params.output_volume),
        };

        // Pop the peer stream first; `remote_channels == 0` (no network buffer,
        // or nothing adopted yet) is the empty `net_in` — silence. The mixer
        // says how many *wire* frames this callback consumes: more or fewer
        // than `frames` when it converts between the device and wire rates, so
        // the regulator's pull clock still ticks once per device callback.
        // A callback past `max_callback_frames` breaks the preallocation
        // contract; degrade to one allocation (as the mixer does) rather than
        // panic on the render thread.
        let wire_in_frames = self.mixer.net_in_frames_needed(frames);
        ensure_len(&mut self.remote_interleaved, wire_in_frames * MAX_WIRE_CHANNELS as usize);
        let remote_channels = self.receive_from_network(wire_in_frames, now_ms);
        let net_in = [NetIn {
            interleaved: &self.remote_interleaved[..wire_in_frames * remote_channels],
            channels: remote_channels,
        }];
        let net_in: &[NetIn] = if remote_channels == 0 { &[] } else { &net_in };

        // Send only while a streaming ring is attached: otherwise `net_out` is
        // empty and the mixer skips the conform entirely. The ring is read
        // through its `&self` API (sound shared borrow, see `RingBuffer`).
        let ring = self.local_to_network_buffer.as_ref().filter(|ring| ring.is_streaming());
        let wire_channels = ring.map_or(1, |ring| ring.wire_channels());
        // The mixer yields a varying number of wire frames per call when it
        // converts rates; the staging buffer holds the most it can.
        let wire_out_len = wire_frames_per_callback(frames, self.device_rate, self.wire_rate) * wire_channels;
        ensure_len(&mut self.wire_staging, wire_out_len);
        let mut net_out = [NetOut {
            interleaved: &mut self.wire_staging[..if ring.is_some() { wire_out_len } else { 0 }],
            channels: wire_channels,
            frames: 0,
        }];
        let net_out_slice: &mut [NetOut] = if ring.is_some() { &mut net_out } else { &mut [] };

        let meters = self.mixer.render(
            &controls,
            &mut MixIo {
                device_in: &[DeviceIn { planar: input, channels: in_channels }],
                device_out: &mut [DeviceOut { planar: output, channels: out_channels }],
                net_in,
                net_out: net_out_slice,
            },
        );
        let wire_out_frames = net_out[0].frames;

        if let Some(ring) = ring {
            ring.write(&self.wire_staging[..wire_out_frames * wire_channels]);
        }

        let metered = |channels: usize| channels.min(MAX_DEVICE_CHANNELS as usize);
        self.publish_meters(&self.params.input_meters, &meters.input_peaks[..metered(in_channels.min(send_channels))], frames);
        self.publish_meters(&self.params.output_meters, &meters.output_peaks[..metered(out_channels)], frames);

        true
    }

    /// Advance a stream's meters by one callback, given one peak per channel.
    /// Channels the stream no longer has are cleared, so they neither count
    /// toward the whole-stream readings nor reappear with an old reading.
    fn publish_meters(&self, shared: &StreamMeters, peaks: &[f32], frames: usize) {
        let (active, removed) = shared.channels.split_at(peaks.len());
        let previous = shared.count.swap(peaks.len() as u32, Ordering::Relaxed) as usize;
        for meter in &removed[..previous.saturating_sub(peaks.len())] {
            meter.clear();
        }
        for (meter, &peak) in active.iter().zip(peaks) {
            self.publish_meter(meter, peak, frames);
        }
    }

    /// Advance `shared` by one callback and publish it. Only the audio thread
    /// writes a meter, except for a reset, whose flag is consumed here so a
    /// racing reset is not lost.
    fn publish_meter(&self, shared: &SharedMeter, block_peak: f32, frames: usize) {
        let reset = shared.peak_reset.swap(false, Ordering::Acquire);
        let meter = Meter {
            level: load_f32(&shared.level),
            peak: if reset { 0.0 } else { load_f32(&shared.peak) },
            hold_frames: if reset { 0 } else { shared.hold_frames.load(Ordering::Relaxed) },
        }
        .update(block_peak, frames, self.device_rate);
        store_f32(&shared.level, meter.level);
        store_f32(&shared.peak, meter.peak);
        shared.hold_frames.store(meter.hold_frames, Ordering::Relaxed);
        if block_peak >= 1.0 {
            shared.clipped.store(true, Ordering::Relaxed);
        }
    }

    /// Receive `frames` frames of remote audio into `remote_interleaved` from
    /// the regulator. Returns the stream's channel count — read after the
    /// regulator's Acquire (WEB-53 Bug 3) — or `0` when no network buffer is
    /// attached or it cannot serve `frames` (the caller treats that as
    /// silence). The regulator must have been built with a callback capacity of
    /// at least `frames`.
    ///
    /// The regulator's concealed-vs-real distinction is informational and
    /// must NOT gate playback: concealed audio is the entire point of jitter
    /// buffering and must be played to avoid clicks.
    fn receive_from_network(&mut self, frames: usize, now_ms: f64) -> usize {
        match self.network_to_local_buffer.as_ref() {
            Some(regulator) => regulator.pop_frames_at(&mut self.remote_interleaved, frames, now_ms),
            None => 0,
        }
    }
}

// ==============================================================================
// Tests
// ==============================================================================
//
// Run on the native target via `npm run test`.
// Only the pure DSP math functions are tested here; the unsafe ring-buffer /
// regulator pointer paths are covered structurally elsewhere.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::{MAX_DEVICE_SAMPLE_RATE, MIN_DEVICE_SAMPLE_RATE};

    /// Tolerance for floating-point comparisons.
    const EPS: f32 = 1e-4;

    // --- Meter ballistics ----------------------------------------------------

    /// Run `seconds` of silent callbacks of `frames` frames through `meter`.
    fn silence_for(mut meter: Meter, seconds: f32, frames: usize) -> Meter {
        let callbacks = (seconds * WIRE_SAMPLE_RATE as f32 / frames as f32).round() as usize;
        for _ in 0..callbacks {
            meter = meter.update(0.0, frames, WIRE_SAMPLE_RATE);
        }
        meter
    }

    /// Instant attack; the bar falls at the configured dB/s while the peak
    /// holds; the hold then falls at the same rate; and every rate is the same
    /// at any callback size, because it is timed in frames, not callbacks.
    #[test]
    fn test_meter_ballistics_sequence_is_independent_of_block_size() {
        let fall_after = |seconds: f32| db_to_amplitude(-METER_FALL_DB_PER_SEC * seconds);
        for frames in [128usize, 256] {
            let start = Meter { level: 0.0, peak: 0.0, hold_frames: 0 };
            let hit = start.update(0.5, frames, WIRE_SAMPLE_RATE);
            assert_eq!((hit.level, hit.peak), (0.5, 0.5), "{frames}: attack must be instant");

            let held = silence_for(hit, 1.0, frames);
            assert!((held.level - 0.5 * fall_after(1.0)).abs() < 1e-3, "{frames}: bar after 1 s: {}", held.level);
            assert_eq!(held.peak, 0.5, "{frames}: peak must hold for {PEAK_HOLD_SECS} s");

            // Hold expires at 1.5 s; one further second of fall.
            let fallen = silence_for(held, PEAK_HOLD_SECS, frames);
            assert!(fallen.peak < 0.5, "{frames}: peak must fall once the hold expires");
            assert!((fallen.peak - 0.5 * fall_after(1.0)).abs() < 2e-3, "{frames}: peak after the hold: {}", fallen.peak);

            let gone = silence_for(fallen, 10.0, frames);
            assert_eq!((gone.level, gone.peak), (0.0, 0.0), "{frames}: a long silence must flush to exact zero");
        }
    }

    /// Regression: a reset clears the peak but not the bar. The marker must
    /// not drop below the falling bar for the hold time (it follows the bar).
    #[test]
    fn test_meter_peak_never_below_level_after_reset() {
        let hit = Meter { level: 0.0, peak: 0.0, hold_frames: 0 }.update(0.5, 128, WIRE_SAMPLE_RATE);
        let reset = Meter { peak: 0.0, hold_frames: 0, ..hit };
        let mut meter = reset;
        for _ in 0..200 {
            meter = meter.update(0.0, 128, WIRE_SAMPLE_RATE);
            assert!(meter.peak >= meter.level, "peak {} below bar {}", meter.peak, meter.level);
        }
        assert!(meter.level > 0.0 && meter.peak > 0.0);
    }

    /// Regression: an infinite sample, which a peer's 32-bit float packet can
    /// carry, used to pin the bar and the peak at infinity for good.
    #[test]
    fn test_meter_recovers_from_an_infinite_sample() {
        let start = Meter { level: 0.0, peak: 0.0, hold_frames: 0 };
        let hit = start.update(f32::INFINITY, 128, WIRE_SAMPLE_RATE);
        assert!(hit.level > 1.0, "it must still read as over full scale: {}", hit.level);
        // The hold (1.5 s), then 180 dB from the ceiling to the floor (9 s).
        let gone = silence_for(hit, 11.0, 128);
        assert_eq!((gone.level, gone.peak), (0.0, 0.0), "silence must bring the meter back to zero");
    }

    // --- process() wiring, end to end --------------------------------------

    /// A processor wired to `ring` (streaming) with no regulator attached, so
    /// the peer stream is silence and the output carries only the local
    /// monitor. `ring` must already live where it will stay: the processor
    /// keeps a raw pointer to it.
    fn networked_processor(params: &'static AudioParams, ring: &mut RingBuffer) -> AudioProcessor {
        ring.set_streaming(true);
        // SAFETY: `ring` is borrowed for the processor's lifetime in these
        // tests; the processor never outlives the stack local.
        let ring_ptr = unsafe { SharedPtr::new(ring as *mut RingBuffer) };
        matched_rate_processor(params, ring_ptr, SharedPtr::null(), RENDER_QUANTUM_FRAMES).expect("matched rates build")
    }

    /// `with_network` at the wire rate on both sides: only the ring,
    /// regulator and callback size vary between these tests.
    fn matched_rate_processor(
        params: &'static AudioParams,
        ring: SharedPtr<RingBuffer>,
        regulator: SharedPtr<crate::stream::regulator::Regulator>,
        frames: usize,
    ) -> Result<AudioProcessor, MixError> {
        AudioProcessor::with_network(params, ring, regulator, frames, WIRE_SAMPLE_RATE, WIRE_SAMPLE_RATE)
    }

    /// `frames` of planar capture (`[ch * frames + frame]`) where channel `ch`
    /// holds the constant `levels[ch]` — distinct per channel, so a dropped,
    /// swapped or duplicated channel is detectable downstream.
    fn planar_capture(levels: &[f32], frames: usize) -> Vec<f32> {
        let mut input = vec![0.0f32; levels.len() * frames];
        for (ch, &level) in levels.iter().enumerate() {
            input[ch * frames..(ch + 1) * frames].fill(level);
        }
        input
    }

    /// End-to-end wiring of `process()` at a real multichannel capture width:
    /// gain → peak → interleave-once → (ring write AND monitor mix). The pure
    /// helpers each have their own matrix test; what this pins is that
    /// `process` hands each of them the right buffer in the right layout —
    /// e.g. feeding the still-planar `gained_buffer` to `map_to_output`, or
    /// writing the wrong buffer to the ring, would pass every other test.
    #[test]
    fn test_process_stereo_capture_feeds_ring_and_monitor() {
        const FRAMES: usize = 128;
        const LEFT: f32 = 0.25;
        const RIGHT: f32 = -0.5;

        let params: &'static AudioParams = Box::leak(Box::new(AudioParams::default()));
        params.set_monitor_mix(1.0).unwrap();

        let mut ring = RingBuffer::new();
        ring.set_wire_format(2);
        let mut processor = networked_processor(params, &mut ring);

        let input = planar_capture(&[LEFT, RIGHT], FRAMES);
        let mut output = vec![-99.0f32; FRAMES * 2];
        assert!(processor.process(&input, 2, &mut output, 2, 0.0));

        // The network path must see interleaved stereo: L,R per frame — not
        // planar, not one channel, not an average.
        assert_eq!(
            ring.available(),
            (FRAMES * 2) as u32,
            "a stereo quantum must contribute frames * 2 samples to the wire"
        );
        let mut wire = vec![-99.0f32; FRAMES * 2];
        assert!(ring.read(&mut wire));
        for frame in 0..FRAMES {
            assert!(
                (wire[frame * 2] - LEFT).abs() < EPS,
                "wire frame {frame} channel 0: expected {LEFT}, got {}",
                wire[frame * 2]
            );
            assert!(
                (wire[frame * 2 + 1] - RIGHT).abs() < EPS,
                "wire frame {frame} channel 1: expected {RIGHT}, got {}",
                wire[frame * 2 + 1]
            );
        }

        // All-local passes the capture to the output planes unchanged, with
        // both source channels still distinguishable (no downmix, no
        // channel-0-only copy). The peer stream is silence (no regulator).
        for frame in 0..FRAMES {
            let left = output[frame];
            let right = output[FRAMES + frame];
            assert!(
                (left - LEFT).abs() < EPS,
                "output plane 0 frame {frame}: expected {}, got {left}",
                LEFT
            );
            assert!(
                (right - RIGHT).abs() < EPS,
                "output plane 1 frame {frame}: expected {}, got {right}",
                RIGHT
            );
        }
    }

    /// Regression test: the transports frame every outbound packet at the
    /// session's fixed send width (`RingBuffer::wire_channels`, chosen at
    /// connect time), so when the capture is NARROWER than the send width —
    /// a mono-only device against a stereo send — `process` must conform
    /// before writing. Writing `frames * in_channels`
    /// instead would pack two mono quantums into one "stereo" packet, which
    /// the peer decodes as double-speed garble.
    #[test]
    fn test_process_conforms_mono_capture_to_stereo_wire_width() {
        const FRAMES: usize = 128;
        const LEVEL: f32 = 0.4;

        let params: &'static AudioParams = Box::leak(Box::new(AudioParams::default()));

        let mut ring = RingBuffer::new();
        ring.set_wire_format(2); // the wire is stereo …
        let mut processor = networked_processor(params, &mut ring);

        // … but the browser granted mono.
        let input = planar_capture(&[LEVEL], FRAMES);
        let mut output = vec![0.0f32; FRAMES * 2];
        assert!(processor.process(&input, 1, &mut output, 2, 0.0));

        assert_eq!(
            ring.available(),
            (FRAMES * 2) as u32,
            "a mono quantum must still contribute frames * wire_channels samples to the wire"
        );
        let mut wire = vec![-99.0f32; FRAMES * 2];
        assert!(ring.read(&mut wire));
        for (i, &sample) in wire.iter().enumerate() {
            assert!(
                (sample - LEVEL).abs() < EPS,
                "wire sample {i}: mono capture must be duplicated into both wire channels, got {sample}"
            );
        }
    }

    /// A full-width device (capture and playback at `MAX_DEVICE_CHANNELS`,
    /// well past the wire ceiling) must not make the processor's wire-width
    /// buffers grow: a `resize` on the render thread allocates. (The mixer's
    /// device-width buffers are pinned in `mixer.rs`.)
    #[test]
    fn test_process_full_width_device_never_resizes_scratch() {
        const FRAMES: usize = 128;
        const WIDE: usize = MAX_DEVICE_CHANNELS as usize;

        let params: &'static AudioParams = Box::leak(Box::new(AudioParams::default()));
        let mut ring = RingBuffer::new();
        ring.set_wire_format(2);
        let mut processor = networked_processor(params, &mut ring);
        let lens = |p: &AudioProcessor| [p.remote_interleaved.len(), p.wire_staging.len()];
        let before = lens(&processor);

        let levels: Vec<f32> = (0..WIDE).map(|c| 0.01 * (c + 1) as f32).collect();
        let input = planar_capture(&levels, FRAMES);
        let mut output = vec![0.0f32; FRAMES * WIDE];
        assert!(processor.process(&input, WIDE, &mut output, WIDE, 0.0));

        assert_eq!(lens(&processor), before, "no scratch buffer may resize on the render thread");
    }

    /// A callback larger than `max_callback_frames` (a host with a 256- or
    /// 512-frame callback built with the default capacity) must degrade, not
    /// panic on the render thread, and the oversized capture must still reach
    /// the ring.
    #[test]
    fn test_process_callback_beyond_max_frames_degrades() {
        const FRAMES: usize = RENDER_QUANTUM_FRAMES * 2;
        const LEVEL: f32 = 0.25;

        let params: &'static AudioParams = Box::leak(Box::new(AudioParams::default()));
        let mut ring = RingBuffer::new();
        ring.set_wire_format(1);
        let mut processor = networked_processor(params, &mut ring);

        let input = planar_capture(&[LEVEL], FRAMES);
        let mut output = vec![0.0f32; FRAMES];
        assert!(processor.process(&input, 1, &mut output, 1, 0.0));

        let mut wire = vec![0.0f32; FRAMES];
        assert!(ring.read(&mut wire), "the whole oversized callback must reach the ring");
        assert!(wire.iter().all(|&s| (s - LEVEL).abs() < EPS));
    }

    /// Input mute zeroes what the ring (and local monitor) see, after the
    /// meter has already measured the post-gain capture — so a live-room
    /// self-mute or admin remote mute keeps the hub's packet clock and the
    /// local input meters intact. Run two muted callbacks: the first may
    /// still be ramping to silence; the second must be exact zeros on the wire.
    #[test]
    fn test_process_input_mute_zeroes_send_and_keeps_meter() {
        const FRAMES: usize = 128;
        const LEVEL: f32 = 0.4;

        let params: &'static AudioParams = Box::leak(Box::new(AudioParams::default()));
        params.set_monitor_mix(1.0).unwrap();
        params.set_input_muted(true);

        let mut ring = RingBuffer::new();
        ring.set_wire_format(1);
        let mut processor = networked_processor(params, &mut ring);

        let input = planar_capture(&[LEVEL], FRAMES);
        let mut output = vec![-99.0f32; FRAMES];
        assert!(processor.process(&input, 1, &mut output, 1, 0.0));
        assert!(processor.process(&input, 1, &mut output, 1, 0.0));

        assert!(
            params.get_input_level() > 0.0,
            "the meter must still read the unmuted post-gain capture, got {}",
            params.get_input_level()
        );
        assert!(
            (params.get_input_peak() - LEVEL).abs() < EPS,
            "peak hold must reflect the input level {LEVEL}, got {}",
            params.get_input_peak()
        );

        // Discard the first (possibly ramping) quantum; the second must be silence.
        let mut wire = vec![-99.0f32; FRAMES];
        assert!(ring.read(&mut wire));
        assert!(ring.read(&mut wire), "muted capture must still produce wire frames");
        assert!(
            wire.iter().all(|&s| s == 0.0),
            "a fully-muted quantum must write exact zeros to the ring"
        );
        assert!(
            output.iter().all(|&s| s == 0.0),
            "mute also silences the local monitor of the capture"
        );
    }

    /// The meter is measured after input gain and the clip light is a latch:
    /// it lights when a sample reaches full scale (not just below), survives
    /// silence, and only `reset_input_peak` clears it, with the peak hold.
    #[test]
    fn test_process_latches_clip_after_gain_until_reset() {
        const FRAMES: usize = 128;
        let params: &'static AudioParams = Box::leak(Box::new(AudioParams::default()));
        let mut processor = AudioProcessor::new(params);
        let mut out = vec![0.0f32; FRAMES];

        processor.process(&vec![0.999; FRAMES], 1, &mut out, 1, 0.0);
        assert!(!params.get_input_clipped(), "just below full scale is not a clip");

        params.set_input_gain(2.0).unwrap();
        processor.process(&vec![0.5; FRAMES], 1, &mut out, 1, 0.0);
        processor.process(&vec![0.5; FRAMES], 1, &mut out, 1, 0.0); // past the gain ramp
        assert!(params.get_input_clipped(), "0.5 at +6 dB reaches full scale");
        assert_eq!(params.get_input_peak(), 1.0, "the meter reads after input gain");

        processor.process(&vec![0.0; FRAMES], 1, &mut out, 1, 0.0);
        assert!(params.get_input_clipped(), "the clip light latches through silence");

        params.reset_input_peak();
        assert!(!params.get_input_clipped());
        assert_eq!(params.get_input_peak(), 0.0);
    }

    /// The output meter reads what the device plays: after the monitor
    /// mix and the output volume, so boosting the output past full scale clips
    /// it while the input meter stays clean. The two meters share no state:
    /// resetting one leaves the other's peak and clip latch alone.
    #[test]
    fn test_process_meters_output_after_volumes_independently_of_input() {
        const FRAMES: usize = 128;
        let params: &'static AudioParams = Box::leak(Box::new(AudioParams::default()));
        let mut processor = AudioProcessor::new(params);
        let mut out = vec![0.0f32; FRAMES];
        let mut run = |level: f32| {
            processor.process(&vec![level; FRAMES], 1, &mut out, 1, 0.0);
        };

        run(0.5);
        assert_eq!(params.get_output_level(), 0.0, "at the default all-remote mix the capture is not heard");

        params.set_monitor_mix(1.0).unwrap();
        params.set_output_volume(0.25).unwrap();
        run(0.0); // settle on the new mix and volume in silence: their ramps overshoot as they cross
        params.reset_output_peak();
        run(0.5);
        assert_eq!(params.get_output_peak(), 0.125, "0.5 all local through an output volume of 0.25");
        assert_eq!(params.get_input_peak(), 0.5, "the mix and volume do not move the input meter");

        params.set_output_volume(1.5).unwrap();
        run(0.75);
        run(0.75);
        assert!(params.get_output_clipped(), "0.75 boosted by 1.5 passes full scale");
        assert_eq!(params.get_output_level(), 1.125, "the reading is not clamped at full scale");
        assert!(!params.get_input_clipped());

        params.reset_input_peak();
        assert!(params.get_output_clipped(), "an input reset must not clear the output's clip light");
        assert_eq!(params.get_output_peak(), 1.125);

        run(1.0);
        params.reset_output_peak();
        assert!(!params.get_output_clipped());
        assert_eq!(params.get_output_peak(), 0.0);
        assert!(params.get_input_clipped(), "an output reset must not clear the input's clip light");
        assert_eq!(params.get_input_peak(), 1.0);
    }

    /// Every channel has its own meter, the whole-stream readings are the
    /// loudest channel's, and a channel that goes away takes its reading and
    /// clip latch with it: narrowing a stream must not leave a hidden channel
    /// holding the clip light on, nor bring the old reading back on widening.
    #[test]
    fn test_process_meters_each_channel_and_forgets_removed_ones() {
        const FRAMES: usize = 128;
        let params: &'static AudioParams = Box::leak(Box::new(AudioParams::default()));
        params.set_monitor_mix(1.0).unwrap();
        let mut processor = AudioProcessor::new(params);
        let mut run = |levels: &[f32]| {
            let mut out = vec![0.0f32; FRAMES * levels.len()];
            processor.process(&planar_capture(levels, FRAMES), levels.len(), &mut out, levels.len(), 0.0);
        };
        assert_eq!((params.get_input_meter_channels(), params.get_output_meter_channels()), (0, 0), "nothing metered yet");

        run(&[0.25, 1.0]);
        assert_eq!((params.get_input_meter_channels(), params.get_output_meter_channels()), (2, 2));
        type Reading = fn(&AudioParams, u32) -> f32;
        let readings: [(&str, Reading); 4] = [
            ("input level", AudioParams::get_input_channel_level),
            ("input peak", AudioParams::get_input_channel_peak),
            ("output level", AudioParams::get_output_channel_level),
            ("output peak", AudioParams::get_output_channel_peak),
        ];
        for (name, get) in readings {
            let read = [0, 1, 2, u32::MAX].map(|ch| get(params, ch));
            assert_eq!(read, [0.25, 1.0, 0.0, 0.0], "{name}: channels past the stream read silence");
        }
        let clipped = |ch| (params.get_input_channel_clipped(ch), params.get_output_channel_clipped(ch));
        assert_eq!([0, 1, u32::MAX].map(clipped), [(false, false), (true, true), (false, false)]);
        assert_eq!((params.get_input_level(), params.get_output_peak()), (1.0, 1.0), "the loudest channel");
        assert!(params.get_input_clipped() && params.get_output_clipped(), "any channel");

        run(&[0.25]);
        assert_eq!((params.get_input_meter_channels(), params.get_output_meter_channels()), (1, 1));
        assert_eq!((params.get_input_level(), params.get_output_peak()), (0.25, 0.25));
        assert!(!params.get_input_clipped() && !params.get_output_clipped());

        run(&[0.25, 0.5]);
        assert_eq!((params.get_input_channel_peak(1), params.get_output_channel_peak(1)), (0.5, 0.5));
        assert_eq!(clipped(1), (false, false), "a returning channel starts clean");

        run(&[1.0, 1.0]);
        params.reset_input_peak();
        assert_eq!([0, 1].map(clipped), [(false, true), (false, true)], "a reset clears every channel of its own meter");
    }

    /// The input meter reads the capture as it is sent: a stereo capture mixed
    /// to a mono send is one bar, at the level of the average, whether or not
    /// packets are flowing yet and while muted. A send at least as wide as the
    /// capture keeps one bar per captured channel, never a duplicated one.
    #[test]
    fn test_process_meters_input_at_the_send_width() {
        const FRAMES: usize = 128;
        for (capture, wire_channels, expected) in [
            (&[0.25, 0.75][..], 1, &[0.5][..]),
            (&[0.5, -0.5], 1, &[0.0]),
            (&[0.25, 0.75], 2, &[0.25, 0.75]),
            (&[0.25], 2, &[0.25]),
        ] {
            for (streaming, muted) in [(false, false), (true, false), (true, true)] {
                let params: &'static AudioParams = Box::leak(Box::new(AudioParams::default()));
                params.set_input_muted(muted);
                let mut ring = RingBuffer::new();
                ring.set_wire_format(wire_channels);
                let mut processor = networked_processor(params, &mut ring);
                ring.set_streaming(streaming);
                let mut out = vec![0.0f32; FRAMES];
                processor.process(&planar_capture(capture, FRAMES), capture.len(), &mut out, 1, 0.0);

                let case = format!("{capture:?} sent as {wire_channels} ch, streaming {streaming}, muted {muted}");
                assert_eq!(params.get_input_meter_channels() as usize, expected.len(), "{case}");
                for (ch, &peak) in expected.iter().enumerate() {
                    assert_eq!(params.get_input_channel_peak(ch as u32), peak, "{case}, bar {ch}");
                }
            }
        }
    }

    /// Regression: a reset that lands between the audio thread's read and
    /// write of the meter used to be overwritten by the old peak. Simulate the
    /// lost zeroing (flag raised, stale peak still stored): the next callback
    /// must drop the stale peak rather than hold it.
    #[test]
    fn test_process_honours_reset_flag_over_stale_peak() {
        const FRAMES: usize = 128;
        let params: &'static AudioParams = Box::leak(Box::new(AudioParams::default()));
        let mut processor = AudioProcessor::new(params);
        let mut out = vec![0.0f32; FRAMES];

        processor.process(&vec![0.8; FRAMES], 1, &mut out, 1, 0.0);
        assert_eq!(params.get_input_peak(), 0.8);

        params.reset_input_peak();
        store_f32(&params.input_meters.channels[0].peak, 0.8); // the audio thread's stale write-back
        processor.process(&vec![0.0; FRAMES], 1, &mut out, 1, 0.0);
        let level = params.get_input_level();
        assert!(level < 0.8, "the bar has started to fall: {level}");
        assert_eq!(params.get_input_peak(), level, "stale peak must not be held; the marker restarts at the bar");
    }

    /// A regulator whose FIFO is smaller than the callbacks the processor will
    /// carry would silence the peer on every pop; the mismatch must be caught
    /// at construction, not discovered as silence.
    #[test]
    fn test_with_network_rejects_mismatched_regulator() {
        use crate::stream::regulator::{JitterBuffer, Regulator};
        let params: &'static AudioParams = Box::leak(Box::new(AudioParams::default()));
        // Default capacity is one packet (64 frames); callbacks are 128.
        let reg = Box::leak(Box::new(Regulator::with_params(1, 64, 48_000, JitterBuffer::Fixed { tolerance_ms: 5.0 })));
        let result = matched_rate_processor(params, SharedPtr::null(), SharedPtr::from_static(reg), RENDER_QUANTUM_FRAMES);
        assert!(matches!(result, Err(MixError::RegulatorCapacity { capacity: 64, .. })));

        // Capacity is fine but the regulator runs at a rate other than the wire's.
        let reg = Box::leak(Box::new(Regulator::with_params(1, 64, 44_100, JitterBuffer::Fixed { tolerance_ms: 5.0 }).with_callback_capacity(RENDER_QUANTUM_FRAMES)));
        let result = matched_rate_processor(params, SharedPtr::null(), SharedPtr::from_static(reg), RENDER_QUANTUM_FRAMES);
        assert!(matches!(result, Err(MixError::RegulatorRate { regulator_rate: 44_100, .. })));
    }

    /// An unsupported rate is an `Err` even with a regulator attached: the
    /// rate check runs before the sizing math (0 Hz would divide by zero) and
    /// the regulator asserts (a sub-minimum rate would trip the capacity one).
    #[test]
    fn test_with_network_returns_err_for_unsupported_device_rate() {
        use crate::stream::regulator::{JitterBuffer, Regulator};
        let params: &'static AudioParams = Box::leak(Box::new(AudioParams::default()));
        let reg = Box::leak(Box::new(Regulator::with_params(1, 64, WIRE_SAMPLE_RATE, JitterBuffer::Fixed { tolerance_ms: 5.0 })));
        for device_rate in [0, MIN_DEVICE_SAMPLE_RATE - 1, MAX_DEVICE_SAMPLE_RATE + 1] {
            let result = AudioProcessor::with_network(params, SharedPtr::null(), SharedPtr::from_static(reg), RENDER_QUANTUM_FRAMES, device_rate, WIRE_SAMPLE_RATE);
            assert!(matches!(result, Err(MixError::UnsupportedRates { .. })), "device rate {device_rate}");
        }
    }

    /// The processor must hand the peer stream to the mixer at the width and
    /// frame count the regulator returned: a 256-fpp peer served by 128-frame
    /// callbacks (a packet split across callbacks) reaches the output intact.
    /// Packet/callback ratios themselves are the regulator's contract, pinned
    /// in its own tests.
    #[test]
    fn test_process_plays_peer_stream_to_output() {
        use crate::stream::regulator::{JitterBuffer, test_support::*, Regulator};
        const FPP: usize = 256;
        const FRAMES: usize = 128;
        const LEVEL: f32 = 0.5;

        let params: &'static AudioParams = Box::leak(Box::new(AudioParams::default()));
        let reg = Box::leak(Box::new(Regulator::with_params(1, FPP, 48_000, JitterBuffer::Fixed { tolerance_ms: 5.0 }).with_callback_capacity(FRAMES)));
        let mut processor = matched_rate_processor(params, SharedPtr::null(), SharedPtr::from_static(reg), FRAMES).expect("matched rates build");
        let input = vec![0.0f32; FRAMES];
        let mut output = vec![0.0f32; FRAMES];
        let mut checked = 0;
        drive_callbacks(reg, (FPP, FRAMES, 1), 120, |_| vec![LEVEL; FPP], |k, now| {
            processor.process(&input, 1, &mut output, 1, now);
            if k >= SETTLE_CALLBACKS {
                checked += 1;
                assert!(output.iter().all(|&s| (s - LEVEL).abs() < EPS), "callback {k}: peer audio must fill the whole callback");
            }
        });
        assert!(checked > 0);
    }

    /// A 96 kHz device on the 48 kHz link (the observed failure): each device
    /// callback must pull the wire frames it spans — half as many — so the
    /// peer's tone plays at its own pitch. Pulling a device-sized 128 frames
    /// per callback plays it at double speed and, with the pull clock running
    /// twice the packet rate, conceals half of every pop.
    #[test]
    fn test_process_plays_peer_at_device_rate() {
        use crate::audio::dsp::test_signals::{measured_hz, tones};
        use crate::stream::regulator::{JitterBuffer, test_support::*, Regulator};
        const DEVICE_RATE: u32 = 96_000;
        const TONE: f32 = 1000.0;
        // One packet per callback: 64 wire frames span one 128-frame callback.
        const FPP: usize = 64;

        let params: &'static AudioParams = Box::leak(Box::new(AudioParams::default()));
        let reg = Box::leak(Box::new(
            Regulator::with_params(1, FPP, WIRE_SAMPLE_RATE, JitterBuffer::Fixed { tolerance_ms: 5.0 })
                .with_callback_capacity(wire_frames_per_callback(RENDER_QUANTUM_FRAMES, DEVICE_RATE, WIRE_SAMPLE_RATE)),
        ));
        let mut processor = AudioProcessor::with_network(
            params,
            SharedPtr::null(),
            SharedPtr::from_static(reg),
            RENDER_QUANTUM_FRAMES,
            DEVICE_RATE,
            WIRE_SAMPLE_RATE,
        )
        .expect("a 96 kHz device converts to the wire rate");
        let input = vec![0.0f32; RENDER_QUANTUM_FRAMES];
        let mut output = vec![0.0f32; RENDER_QUANTUM_FRAMES];
        let mut played = Vec::new();
        drive_callbacks(reg, (FPP, FPP, 1), 300, |seq| tones(&[TONE], 0.5, WIRE_SAMPLE_RATE, seq * FPP, FPP), |k, now| {
            processor.process(&input, 1, &mut output, 1, now);
            if k >= SETTLE_CALLBACKS {
                played.extend_from_slice(&output);
            }
        });
        let pitch = measured_hz(&played, 1, 0, DEVICE_RATE, 0);
        assert!((pitch - TONE).abs() < 10.0, "a {TONE} Hz peer tone played at {pitch} Hz");
    }
}
