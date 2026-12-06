# Plan: Bring samples, gain and meters in line with the audio-levels standard

## Context

The standard in [`docs/audio-levels.md`](../docs/audio-levels.md) (summarized
in `AGENTS.md`, "Audio Levels") fixes how WebTrip represents samples,
amplitude settings, controls and meters. It was written after the code, and
the code breaks it in several places. This plan changes the code to match.
The doc is the spec: where this plan and the doc disagree, the doc wins.
Raise the disagreement with the user before choosing.

Decisions the user made while writing the standard. Don't revisit them
during implementation:

- **Samples:** `f32`, full scale ±1.0. The only conversions are the wire codec
  and file formats.
- **Amplitude values:** one `f32` linear multiplier.
  - 0.0 gives exact silence and 1.0 is bit-for-bit transparent.
  - Values must be finite and ≥ 0, clamped to a per-control maximum.
  - Mute is 0.0, not a separate flag.
  - Changes ramp linearly across one block.
- **No integer encodings** anywhere for amplitude.
- **APIs and persistence carry the linear `f32`.** People see dB.
- **Clipping only where samples become fixed-point.** The internal ±1.0
  clamps go.
- **Ranges:**
  - Output and monitor faders: −∞ … +6 dB, using the taper table in the doc.
  - Input: ±24 dB trim plus a mute button.
  - Defaults: input 0 dB, output 0 dB, monitor off.
- **Meters:**
  - The API publishes linear sample peak (not RMS) and the UI converts to
    dBFS.
  - The scale runs from −60 to +6 dBFS.
  - Peak hold is about 1.5 s; the clip indicator latches until clicked.
- **dB conversions:** one Rust implementation, exported to JavaScript. No
  TypeScript copy.
- **Out of scope:** vs-server's `AlsaConfig` volumes (`crates/api/src/models/device.rs`,
  `i32`) belong to a vs-server API contract and hardware ALSA mixer controls.
  Leave them alone.

Pre-release project: no compatibility shims and no migration of old saved
settings (see "Demo settings" below).

## Before this change

| Where | Today | Breaks the standard because |
|---|---|---|
| `crates/core/src/audio/params.rs` | `input_gain_db: AtomicI32` (dB×100, ±20); `output_volume`/`monitor_volume: AtomicU32` (×1000, 0–1); meters `db_level`/`peak_db_level: AtomicI32` (`(dB+60)×100`); `encode_db`/`decode_db`/`encode_volume`/`decode_volume`/`db_to_percent` | integer encodings; gain set in dB; volume capped at 1.0; percent getters |
| `params.rs` JS API (macro `audio_param_methods!`) | `setInputGain(dB)`, `setOutputVolume(0–1)`, `setMonitorVolume(0–1)`, `getDbLevel`, `getPeakDbLevel`, `getVolumeLevel`/`getPeakLevel` (percent) | dB and percent at the API |
| `crates/core/src/audio/processor.rs` | `amplitude_to_db` (clamped to −60..0), `db_to_linear`, `compute_peak_update` (dB domain, decay 0.15 dB per callback, hold 560 callbacks), decodes controls each callback | conversions clamp; ballistics assume 128 frames at 48 kHz; meter is RMS |
| `crates/core/src/audio/dsp.rs` `apply_gain` | `(inp * gain).clamp(-1.0, 1.0)` | internal clamp; 1.0 not transparent |
| `crates/core/src/audio/mixer.rs` `render` | output `(sample * output_volume).clamp(-1.0, 1.0)`; `MixMeters { input_rms }` from `max_channel_rms` | internal clamp; RMS meter; no ramping |
| `website/src/pages/demo/Demo.tsx` + `Slider.tsx` | input −20..+20 dB slider; output/monitor 0–100 % sliders (`v / 100`) | percent UI |
| `website/src/pages/demo/settings.ts` | stores `inputGain` (dB), `outputVolume`/`monitorVolume` (percent) | dB/percent persisted |
| `website/src/pages/demo/LevelMeter.tsx` | uses percent and dB getters; scale −60..0; clip light from RMS ≥ −0.5 dB with hysteresis | not peak; no headroom above 0; clip isn't sample-based or latching |

The wire codec (`protocol.rs`) already converted only at the boundary and
already clamped on integer encode, so it is unchanged.

## Changes

### 1. Shared level helpers: new `crates/core/src/audio/level.rs`

- A public module (`pub mod level` in `audio/mod.rs`) holds the only
  conversions. They moved here from `processor.rs`.
- `pub fn db_to_amplitude(db: f32) -> f32`:
  - Returns `10^(db/20)`.
  - −∞ returns exactly 0.0, and 0.0 dB returns exactly 1.0 (special-cased
    so `powf` rounding can't break transparency).
- `pub fn amplitude_to_db(amplitude: f32) -> f32`:
  - Returns `20·log10(amplitude)`.
  - 0.0 (and anything ≤ 0) returns −∞.
  - No range clamping; clamping is the display's job.
- Both are exported to JS as `dbToAmplitude` / `amplitudeToDb`
  (`#[cfg_attr(feature = "wasm", wasm_bindgen(js_name = ...))]`).
- Range constants:
  - `INPUT_GAIN_MAX_DB = 24.0` and `INPUT_TRIM_MIN_DB = -24.0`. The trim floor
    is a UI convention; the engine doesn't enforce it.
  - `FADER_MAX_DB = 6.0`.
  - `METER_MIN_DBFS = -60.0` and `METER_MAX_DBFS = 6.0`.
- `input_gain_max()` and `fader_max()` return the linear maximums
  (`db_to_amplitude` of the dB constants). `powf` isn't `const`, and a
  hand-written literal would duplicate the dB value.
- wasm-bindgen can't export constants as values, so a private `js` module
  (wasm feature only) exports one getter per constant: `inputGainMaxDb()`,
  `inputTrimMinDb()`, `faderMaxDb()`, `meterMinDbfs()`, `meterMaxDbfs()`.
  The demo never redefines these values.
- `db_to_linear`, `MIN_DB`, `MAX_DB` and the fixed-point helpers in
  `params.rs` are deleted.

### 2. `AudioParams` storage and API (`params.rs`)

- Every amplitude field is an `AtomicU32` holding `f32` bits:
  - controls: `input_gain`, `output_volume`, `monitor_volume`
  - meters: `input_level` (bar, linear), `input_peak` (peak hold, linear)
- `input_peak_hold_frames: AtomicU32` is the device frames left before the
  peak hold falls. It counts frames, not callbacks.
- `input_clipped: AtomicBool` is a latched clip flag.
- `pub(crate) fn load_f32` / `store_f32` hold the `to_bits`/`from_bits`
  conversion in one place; the processor uses them too.
- Defaults: `input_gain` 1.0, `output_volume` 1.0, `monitor_volume` 0.0.
- Setters take a linear `f32` and go through one private
  `set_amplitude(atomic, value, max)`:
  - Non-finite or negative input returns `Err(InvalidAmplitude { value })`
    and leaves the setting unchanged. `InvalidAmplitude` implements
    `Display` and `Error`, and with the wasm feature converts to a `JsError`,
    so the JS setter throws.
  - Values above the control's maximum are clamped to it.
  - `audio_param_methods!` is unchanged: its `-> $ret:ty` already carries the
    `Result`, so each JS method still forwards to the single Rust definition.
- JS surface:
  - `setInputGain(linear)` / `getInputGain()`
  - `setOutputVolume(linear)` / `getOutputVolume()`
  - `setMonitorVolume(linear)` / `getMonitorVolume()`
  - `getInputLevel()`: linear bar level
  - `getInputPeak()`: linear held peak
  - `getInputClipped()`: latched flag
  - `resetInputPeak()`: clears the held peak, its hold time and the clip
    latch. Its doc notes the benign race with the audio thread, which may
    publish a new hold in the same instant.
  - `getCallbackCount()`
- `getDbLevel`, `getPeakDbLevel`, `getVolumeLevel` and `getPeakLevel` are
  removed.
- The struct docs say every amplitude is a linear `f32` stored as bits, and
  point to `level` and `docs/audio-levels.md`.

### 3. Ramping and no clamping (`dsp.rs`, `mixer.rs`)

- `dsp::ramp_at(from, to, frame, frames)` gives the gain at `frame` of a
  linear ramp. It steps once per frame, starting one step past `from`, and
  returns exactly `to` on the last frame.
- `dsp::apply_gain(input, frames, from, to, output)`:
  - The input is planar (`input[ch * frames + frame]`), so every channel of a
    frame gets the same gain (`ramp_at` at `i % frames`).
  - When `from == to` it is a plain multiply, and a copy at 1.0.
  - Nothing is clamped.
- `SimpleMixer` has `applied: Option<MixControls>`, the controls the
  previous `render` ended on:
  - `prepare` sets it to `None`. `render` ramps from
    `applied.unwrap_or(*controls)`, so the first block after `prepare` starts
    at its own controls instead of fading in, then stores the new controls.
  - The output stage ramps `output_volume` and `monitor_volume` with
    `ramp_at`. It skips the monitor add only when both the applied and the
    target monitor value are 0.0.
  - The output clamp is gone.
- `MixControls` docs say each value is a linear multiplier ≥ 0 that the engine
  ramps to.

### 4. Peak metering (`dsp.rs`, `mixer.rs`, `processor.rs`)

- `dsp::sample_peak(samples) -> f32`, the max of `|s|` across every channel,
  replaces `max_channel_rms`. `compute_rms` (used only by the meter) is
  deleted with both functions' tests.
- The meter is measured after input gain, as before.
- `MixMeters { input_peak: f32 }` replaces `input_rms`.
- `processor.rs` replaces `compute_peak_update` with
  `pub(crate) struct Meter { level, peak, hold_frames }` and its pure
  `Meter::update(block_peak, frames, device_rate)`:
  - `fall = db_to_amplitude(-METER_FALL_DB_PER_SEC × frames / device_rate)`,
    with `METER_FALL_DB_PER_SEC = 20.0`, the usual PPM/DAW release.
  - **Bar:** `level = max(block_peak, previous_level × fall)`.
  - **Hold:** if `block_peak ≥ peak`, then `peak = block_peak` and the hold
    restarts at `PEAK_HOLD_SECS (1.5) × device_rate` frames. Otherwise, while
    hold frames remain, `peak` stays and the count drops by `frames`. After
    that, `peak ×= fall`.
  - Readings below `METER_FLOOR` (1e-6, i.e. −120 dBFS) are set to exactly
    0.0, so a falling meter never reaches subnormal floats.
- `AudioProcessor::publish_input_meter(block_peak, frames)` loads the `Meter`
  from `AudioParams`, updates it with the processor's `device_rate`, stores it
  back, and sets `input_clipped` when `block_peak ≥ 1.0`. The audio thread
  never clears the clip flag.

### 5. Demo UI (`website/src/pages/demo/`)

- **New `levels.ts`** holds the UI side of the standard:
  - `levelsFor(m: WebtripModule): Levels` reads the range getters and
    conversions from the loaded wasm module and caches the result per module
    (a `WeakMap`). It is called with `engine.m`, never at module top level,
    because the wasm module may not be loaded yet when `levels.ts` is
    imported.
  - `Levels` carries the dB ranges, the linear maximums (`faderMax`,
    `inputGainMax`), `toDb`/`toAmplitude`, and:
    - `faderPosition(amplitude)` and `faderAmplitude(position)`: the taper
      from the doc's breakpoint table, piecewise linear in dB. The top point
      comes from `faderMaxDb()`. Positions below 0.05 are −∞ (0.0).
      `faderAmplitude` snaps to 0.1 dB, so unity is reachable as exactly
      1.0.
    - `trimDb(amplitude)`: the trim setting in dB, snapped to
      `TRIM_STEP_DB` (0.5) and limited to the trim range.
  - `formatDb(db, unit = "dB")` returns `+3.0 dB`, `0.0 dB`, `−12.5 dB` (true
    minus sign) or `−∞`.
- **`Slider.tsx`** keeps a private `Slider` (a range row with end labels, a
  readout, double-click reset and an optional header slot) and exports two
  controls built on it:
  - **`Fader`**: a range input over position 0..1 in 0.001 steps. It takes
    and emits linear amplitude, shows `formatDb`, and is labeled `−∞` and
    `+6.0` at the ends.
  - **`Trim`**: dB −24..+24 in 0.5 steps. It takes and emits linear
    amplitude, with a **Mute** toggle (`toggle-btn-compact mute-btn`) in the
    header. The readout says `Muted` while muted.
  - Double-click resets either control to its default.
- **`Demo.tsx`:**
  - State holds linear values. `inputGain` is what the engine applies (0
    while muted). `trimGain` is the trim's setting, which muting leaves
    untouched. Moving the trim while muted changes only `trimGain`.
  - Muting sends 0.0; unmuting sends `trimGain`.
  - Output and monitor use `Fader` (defaults 1.0 and 0.0), and input uses
    `Trim` (default 1.0).
  - `applySettings` passes values straight through, with no `/ 100`. It sets
    `trimGain` to the saved gain, or to 1.0 (0 dB) when the saved gain is
    0.0 (muted).
- **`settings.ts`:**
  - `inputGain`, `outputVolume` and `monitorVolume` are linear.
  - Defaults: 1.0, 1.0, 0.0.
  - `resolveSettings(saved, devices, levels)` passes `levels` to `sanitize`,
    which accepts a level only if it is finite and in `[0, control max]`;
    otherwise it uses the default. That also discards out-of-range values
    saved by the old percent and dB demo. There is no other migration, and
    the storage key doesn't change.
  - A muted input is saved as 0.0.
- **`LevelMeter.tsx`:**
  - Reads `getInputLevel()`/`getInputPeak()` and converts with `levels.toDb`.
  - Maps dBFS from `meterMinDbfs()` to `meterMaxDbfs()` onto the bar width.
  - Scale marks: the two ends plus −48, −36, −24, −12, −6, −3 and 0. The 0
    mark has a `unity` class and is styled to stand out.
  - The clip light shows `getInputClipped()`. Clicking the meter or the peak
    readout calls `resetInputPeak()`. The old hysteresis logic is gone.
  - The readout shows `−∞` below the scale and keeps the warm (≥ −12) and hot
    (≥ −3) colors.
  - One segment per dB (`meterMaxDbfs − meterMinDbfs` segments).
  - The label reads "Level (dBFS)".
- **`demo.css`** adds the `unity` mark, a pointer cursor on the meter and
  readout, and the compact mute button.

### 6. Docs that describe the old behavior

- `docs/channel-model.md`:
  - The send-path diagram (③ `apply_gain`, ④ `max_channel_rms`) and the mix
    step ⑬ ("× output_volume, clamp"): ramped gain, sample peak, no clamp.
  - The `max_channel_rms` paragraph (~line 332).
  - The file-map row "Gain, metering, …".
- `docs/architecture.md`:
  - The AudioParams and AudioProcessor diagram labels: "Volume metering
    (RMS → dB)" becomes "Sample-peak metering".
  - Line 61's description.
  - Rename line 189's "AudioParams: Float values only" to the Web Audio
    `AudioParam` it means, so it isn't confused with WebTrip's class.
- `docs/getting-started.md` (~line 96) and `crates/web/README.md` (~line 27):
  where they mention volume, gain and meters, add that values are linear and
  link to the audio-levels doc. The README is a doctest source, so keep its
  code compiling.
- `docs/audio-levels.md` and `AGENTS.md` name the shared helpers
  (`level::db_to_amplitude` / `amplitude_to_db`, `dbToAmplitude` /
  `amplitudeToDb`) and the exported range getters.

## Tests

Following `AGENTS.md` "Testing Guidelines", tests of removed code are deleted
rather than ported: the fixed-point and percent tests in `params.rs`, the
`compute_rms`/`max_channel_rms` tests in `dsp.rs`, the dB and
`compute_peak_update` tests in `processor.rs`, and the clamping tests for
`apply_gain`. The tests that cover the new behavior:

- `level.rs`:
  - `conversions_are_exact_at_silence_and_unity`: 0.0 ↔ −∞ and 0 dB ↔ exactly
    1.0, plus negative input to `amplitude_to_db`.
  - `conversions_use_the_amplitude_formula_on_both_sides_of_unity`: −120,
    −6.02, +6.02 and +40 dB, unclamped.
- `params.rs`, `amplitude_setters_accept_clamp_and_reject_at_their_boundaries`:
  for each setter, 0.0, 0.5 and the maximum are stored exactly; just above
  the maximum clamps; negative, NaN and ±∞ are refused and leave the setting
  unchanged.
- `dsp.rs`:
  - `test_apply_gain_unity_silence_and_boost`: 1.0 is bit-identical, 0.0
    gives exact zeros, and 4.0 is not clamped.
  - `test_apply_gain_ramps_per_frame_across_channels`: the same gain on every
    channel of a frame, rising every frame, ending exactly on `to`.
  - `test_sample_peak_is_largest_magnitude`: empty, negative and above full
    scale.
- `mixer.rs`, `render_ramps_output_changes_and_never_clamps`: no fade-in on
  the first block, boost not clamped, a change ramps and ends exactly on the
  new value, and unity is then transparent. The existing routing test now
  checks `input_peak`.
- `processor.rs`:
  - `test_meter_ballistics_sequence_is_independent_of_block_size`, at 128 and
    256 frames: instant attack, the bar falls 20 dB in 1 s while the peak
    holds, the peak falls once the 1.5 s hold expires, and a long silence
    reaches exactly zero.
  - `test_process_latches_clip_after_gain_until_reset`: 0.999 doesn't clip;
    0.5 at +6 dB does and reads 1.0 on the meter; the latch survives
    silence; `resetInputPeak` clears it and the peak.
- No wasm test: the JS setter throwing on NaN comes from the Rust error,
  which the `params.rs` test covers.

## Verification

1. `npm run check:core`, `npm run check`, `npm run test`, `npm run doc`.
2. `npm run build`, then `npm run serve` and open the demo:
   - The faders show `−∞` at the bottom and `0.0 dB` at 75% of the travel.
   - Double-click resets a fader or the trim.
   - The trim covers ±24 dB, and mute silences the input and restores the
     trim value.
   - The meter reads in dBFS; loud input lights the clip indicator and it
     stays on until clicked.
   - With +24 dB trim on a loud source, the meter goes above 0 dBFS.
   - Changing a fader while audio plays produces no clicks.
   - Reloading restores the linear settings. An old saved value of `100`
     falls back to the default.
3. `npm run test:wasm` if anything under `crates/web` changed beyond
   bindings.
4. Grep the repo (excluding `plans/`, `target/`, `node_modules/`, `pkg/`) for
   `encode_volume`, `db_level`, `getVolumeLevel`, `getDbLevel`, `* 100`,
   `/ 100` and `clamp(-1.0, 1.0)`. The only remaining clamps should be the
   wire codec's.
