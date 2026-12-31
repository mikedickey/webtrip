# Plan: Monitor Mix (remote/local balance)

> **For agentic workers:** REQUIRED SUB-SKILL: Use
> superpowers:subagent-driven-development or superpowers:executing-plans to
> implement this plan task by task. Steps use checkboxes for tracking.

**Goal:** Replace the Monitor fader with an equal-power balance between the
remote audio and your own.

**Architecture:** One `f32` mix in `AudioParams` is turned into two gains by a
helper in `level.rs`. `SimpleMixer` ramps both gains ahead of the output
volume. The demo shows the mix as a balance slider.

**Tech stack:** Rust (native tests, wasm build), React and TypeScript.

The design below is approved and is the spec for the tasks that follow it.

## Intent

The Monitor control looks like an independent volume fader, but it sits
upstream of Output Volume, so "output down, monitor up" is unexpectedly
silent. Replace it with a balance between what you hear from the other
players (remote) and yourself (local). Output Volume stays the master over
both, and silence when it is at zero is expected.

## Goals and non-goals

Goals:

- One control sets the balance: all remote at one end, all local at the
  other, an equal split in the middle.
- Overall loudness stays about even as the control moves.
- The default (all remote) sounds bit-for-bit the same as today's default.

Non-goals:

- Changing Output Volume, input gain, input mute or the meters.
- Changing the desktop app or `jacktrip-nextjs`. The jacktrip.com live room
  calls `setMonitorVolume` and needs its own change when it upgrades WebTrip.
- Changing `monitor_volume` / `monitor_mute` in
  `crates/api/src/models/device.rs`. Those are a vs-server API contract.
- Backward compatibility for the old methods or saved monitor levels.

## Design

### Engine (`webtrip-core`)

`mix` is an `f32` from 0.0 (all remote) to 1.0 (all local), default 0.0:

```text
remote_gain = cos(mix · π/2)
local_gain  = sin(mix · π/2)
output      = (remote × remote_gain + local × local_gain) × output_volume
```

- **The curve is equal-power**, so loudness stays even. Combined peaks can be
  up to 3 dB higher than with a linear split, which would dip about 3 dB in the
  middle.
- **The ends are exact.** 0.0 gives gains of exactly (1, 0) and 1.0 gives
  exactly (0, 1). They are special-cased, because `cos(π/2)` in `f32` is not
  exactly 0.
- **Changes ramp.** Compute both gains for the previous and the new mix once
  per block, then ramp each gain linearly with the existing `ramp_at`. There
  is no trigonometry per sample.
- **A side whose gain is 0 across the whole block is skipped**, not multiplied
  by 0. An infinite or NaN sample times 0 is NaN, so a bad sample on the side
  you can't hear would otherwise reach the output.
- **Nothing clamps** to ±1.0, as in every other mix stage.
- **Mix function:** one helper in `audio/level.rs` turns a mix into the two
  gains. It is not exported to JavaScript, which only needs the mix value.
- **`MixControls`:** `monitor_volume` becomes `monitor_mix`.

### API (`AudioParams`)

- `setMonitorMix(mix)` / `getMonitorMix()` replace `setMonitorVolume` /
  `getMonitorVolume`. The new name stops a caller from passing a volume as a
  mix without noticing.
- The value is stored as `f32` bits in an `AtomicU32`. Values above 1.0 clamp
  to 1.0. Negative, NaN and infinite values are rejected and leave the setting
  unchanged, like the other setters.
- It reuses `set_amplitude` and `InvalidAmplitude`. The error message is
  reworded so that it is also true of a mix.

### Demo (`website/src/pages/demo`)

```text
Monitor Mix                                    Remote
 ●━━━━━━━━━━━━━━━━━━━━━━━━━┿━━━━━━━━━━━━━━━━━━━━━━━━━
 Remote                  50/50                  Local
```

- A slider with linear travel in steps of 0.01, built on the existing
  `Slider`, with its line at the center.
- The readout says `Remote` or `Local` at the ends. In between it shows the
  slider position as remote / local, e.g. `70 / 30`. Screen readers hear the
  same thing in words, e.g. "70% remote, 30% local".
- Double-click resets it to Remote.
- The setting is saved as `monitorMix`, and `monitorVolume` is dropped. The
  storage key doesn't change: an old `monitorVolume` is ignored, so the mix
  starts at its default and the other saved settings survive.

### Behavior to know about

- **Not connected:** remote is silent, so you hear yourself at `local_gain`,
  and nothing at the default.
- **Input muted:** local goes silent, but remote stays at `remote_gain`. At
  all-local you hear nothing.
- **Boost:** the old monitor could go to +6 dB. The mix has no boost of its
  own; Output Volume still goes to +6 dB.

### Docs

- `docs/audio-levels.md`: add a "mix" kind of control (0.0 to 1.0, equal-power,
  shown as a split rather than in dB), and remove monitor from the faders, the
  ranges table and the other places that call it a level.
- `AGENTS.md`: update the Audio Levels summary the same way.
- `docs/channel-model.md` and `docs/architecture.md`: update the mix step in
  the diagrams.

## Tests

- **Mix gains:** the ends are exact, the middle is equal, and
  `remote² + local² = 1` in between.
- **Mixer:** at 0.0 the output is bit-for-bit the remote stream; at 1.0 it is
  bit-for-bit the local capture; a value in between mixes both at the right
  gains; a change ramps and lands exactly on the new gains.
- **Setter:** extend the existing boundary test with the mix and its 1.0
  maximum.
- Update the existing processor and mixer tests that set a monitor volume.
- Check the slider, its readout and saved settings in the running demo.

## Left to the implementer

Helper and component names, the exact error wording, and slider styling
within the existing look.

---

# Implementation

## Global constraints

- Work in `webtrip` only, on a branch from `main`.
- Build and test only through the npm scripts, never `cargo` or `wasm-pack`
  directly.
- Commit, push or open a PR only when the user asks. The tasks have no commit
  steps for that reason.
- Any deviation from this plan needs the user's approval first
  (`plans/AGENTS.md`).
- No compatibility aliases for the removed names.
- `crates/api/src/models/device.rs` stays as it is.

## Review focus

- **A non-finite sample on the silent side:** the side you hear is unaffected.
  Task 1 tests it.
- **Moving the slider during audio:** no click or jump. Task 1 tests the ramp.
- **Settings saved by the old demo:** the mix starts at Remote and everything
  else is restored. Checked in Task 2.
- **A hand-edited `monitorMix` out of range:** it falls back to Remote instead
  of throwing when applied. Checked in Task 2.
- **"Remote" and "Local" labels at the slider's ends:** they stay inside the
  panel on a narrow screen. Checked in Task 2.

## Task 1: Engine and API

**Files** (tests are in the same files):

- `crates/core/src/audio/level.rs`
- `crates/core/src/audio/mixer.rs`
- `crates/core/src/audio/params.rs`
- `crates/core/src/audio/processor.rs`

**Produces:**

- `level.rs`: `pub(crate) fn monitor_mix_gains(mix: f32) -> (f32, f32)`,
  returning `(remote, local)`
- `mixer.rs`: `MixControls::monitor_mix: f32`, replacing `monitor_volume`
- `params.rs`: `set_monitor_mix(&self, mix: f32) -> Result<(), InvalidAmplitude>`
  and `get_monitor_mix(&self) -> f32`, exported to JavaScript as
  `setMonitorMix` / `getMonitorMix`, replacing the monitor volume pair

- [x] **Step 1: Write the gain test in `level.rs`**

```rust
/// The ends must be exact, so all-remote is a no-op and all-local lets no
/// remote through (`cos(π/2)` in `f32` is not 0). Between them the split is
/// equal-power: the squares sum to 1.
#[test]
fn monitor_mix_gains_are_exact_at_the_ends_and_equal_power_between() {
    assert_eq!(monitor_mix_gains(0.0), (1.0, 0.0));
    assert_eq!(monitor_mix_gains(1.0), (0.0, 1.0));
    let (remote, local) = monitor_mix_gains(0.5);
    assert!((remote - local).abs() < 1e-6, "{remote} / {local}");
    assert!(monitor_mix_gains(0.25).0 > monitor_mix_gains(0.25).1, "below the middle favors remote");
    for mix in [0.1, 0.25, 0.5, 0.75, 0.9] {
        let (remote, local) = monitor_mix_gains(mix);
        assert!((remote * remote + local * local - 1.0).abs() < 1e-6, "{mix}");
    }
}
```

- [x] **Step 2: Write the mixer tests in `mixer.rs`**

Change the `controls` helper to take `monitor_mix`. Add a helper that renders
mono capture and a mono peer, one constant each, at a given mix and unity
output: `fn render_mix(mixer: &mut SimpleMixer, monitor_mix: f32, remote: f32, local: f32) -> Vec<f32>`.

```rust
/// Each end of the mix passes its own side bit-for-bit and nothing of the
/// other, even a non-finite sample, which times 0.0 would be NaN.
#[test]
fn monitor_mix_ends_pass_one_side_exactly() {
    for bad in [0.7, f32::INFINITY, f32::NAN] {
        assert_eq!(render_mix(&mut prepared(1), 0.0, 0.3, bad), vec![0.3; FRAMES], "all remote, local {bad}");
        assert_eq!(render_mix(&mut prepared(1), 1.0, bad, 0.3), vec![0.3; FRAMES], "all local, remote {bad}");
    }
}

/// A change of mix ramps both sides across one block, starting from the old
/// gains and landing exactly on the new ones.
#[test]
fn monitor_mix_changes_ramp_both_sides() {
    // Remote only, then local only: each shows one side's ramp by itself.
    for (remote, local, rising) in [(0.5, 0.0, false), (0.0, 0.5, true)] {
        let mut mixer = prepared(1);
        render_mix(&mut mixer, 0.0, remote, local);
        let ramp = render_mix(&mut mixer, 1.0, remote, local);
        assert!(ramp.windows(2).all(|w| (w[1] > w[0]) == rising && w[1] != w[0]), "{ramp:?}");
        let first = remote + (local - remote) / FRAMES as f32;
        assert!((ramp[0] - first).abs() < 1e-6, "starts one step from the old gains: {ramp:?}");
        assert_eq!(ramp[FRAMES - 1], local, "ends exactly on the new gains");
    }
}
```

- [x] **Step 3: Update the existing tests**

- `params.rs`, `amplitude_setters_accept_clamp_and_reject_at_their_boundaries`:
  replace the monitor volume row with
  `("monitor mix", AudioParams::set_monitor_mix, AudioParams::get_monitor_mix, 1.0)`.
- `mixer.rs`, `render_routes_capture_to_wire_monitor_and_meter`: use mix 0.5
  and `REMOTE = -0.25`. With `G = std::f32::consts::FRAC_1_SQRT_2`, plane 0 is
  `(REMOTE + L) * G` and plane 1 is `(REMOTE + R) * G`, both within `EPS`. The
  output peaks are 0.0, `0.75 * G` and 0.0; compare them within `EPS` too,
  since `G` isn't exact. The input peak assertion is unchanged.
- `processor.rs`, `test_process_stereo_capture_feeds_ring_and_monitor`: use mix
  1.0 and expect `LEFT` and `RIGHT` in the output.
- `processor.rs`, `test_process_input_mute_zeroes_send_and_keeps_meter`: use
  mix 1.0.
- `processor.rs`, `test_process_meters_output_after_volumes_independently_of_input`:
  the first case is the default mix, which is all remote. For the second, set
  mix 1.0 and output volume 0.25, and run the block they ramp across on silence
  (`run(0.0)`): the rising mix and falling volume overshoot as they cross, and
  the slow-falling meter would still show it. The next block then gives a peak
  of 0.125. For the third, keep mix 1.0 and output volume 1.5. Reword its comments and messages
  to match.
- `processor.rs`, `test_process_meters_each_channel_and_forgets_removed_ones`:
  use mix 1.0.
- Rename the remaining `monitor_volume: 0.0` fields in the mixer tests.

- [x] **Step 4: Run the tests to see them fail**

Run: `npm run test`

Expected: it doesn't compile, because `monitor_mix_gains`, `monitor_mix` and
`set_monitor_mix` don't exist.

- [x] **Step 5: Implement**

- `monitor_mix_gains`: return the exact pairs for `mix <= 0.0` and
  `mix >= 1.0`, otherwise the cosine and sine of `mix * FRAC_PI_2`.
- `SimpleMixer::render`: get the gains for `from.monitor_mix` and
  `controls.monitor_mix` once, before the sample loop. Ramp each with
  `ramp_at`. Skip a side whose `from` and `to` gains are both 0.0, as the
  current code does for the monitor.
- `params.rs`: store the mix as `monitor_mix: AtomicU32`, default 0.0, through
  `set_amplitude` with a maximum of 1.0. Reword the `InvalidAmplitude` message
  to `a level or mix must be a finite value >= 0, got {value}`.
- `processor.rs`: load `monitor_mix` into `MixControls`.
- Update the doc comments that mention the monitor level or volume, including
  `MixControls` (the mix is not a multiplier), `AudioParams`,
  `output_volume`, the output meter and `FADER_MAX_DB`.

- [x] **Step 6: Verify**

Run each, and expect no failures or warnings from the changed files:
`npm run test`, `npm run check:core`, `npm run check`, `npm run doc`

Then `git grep -niE "monitor_?volume" -- crates ':!crates/api'` should print
nothing.

## Task 2: Demo

**Files:**

- `website/src/pages/demo/Slider.tsx`
- `website/src/pages/demo/Demo.tsx`
- `website/src/pages/demo/settings.ts`
- `website/src/pages/demo/demo.css`

**Consumes:** `params.setMonitorMix(mix: number)` from Task 1.

**Produces:** `MonitorMix({ value, onChange }: { value: number; onChange: (mix: number) => void })`
in `Slider.tsx`.

- [x] **Step 1: Build the WASM module** with `npm run build:wasm`, so the demo
  has the new API and its types.

- [x] **Step 2: Add `MonitorMix` to `Slider.tsx`**

It wraps `Slider` with label `Monitor Mix`, range 0 to 1, step 0.01, `unity`
at 0.5, and a double-click reset to 0. Update the `unity` comment, since the
line can now mark the center of a balance.

| Mix | `display` | `level` (screen readers) |
|---|---|---|
| 0 | `Remote` | `Remote` |
| 0.3 | `70 / 30` | `70% remote, 30% local` |
| 1 | `Local` | `Local` |

Round the percentages to whole numbers. The marks are `Remote` at 0, `50/50`
at 0.5 and `Local` at 1.

`.fader-mark` centers each label on its position, which would push the end
labels past the slider. Add an optional `insetMarks` prop to `Slider` that puts
the class `fader-inset-marks` on the `.fader` element, with this rule:

```css
/* Word labels: the end ones line up with the slider's edges. */
.fader-inset-marks .fader-mark {
  left: calc(100% * var(--fraction));
  transform: translateX(calc(-100% * var(--fraction)));
}
```

- [x] **Step 3: Replace `monitorVolume` with `monitorMix`**

- `settings.ts`: rename the field, default 0, and read it with
  `amplitude("monitorMix", 1)`. Leave `STORAGE_KEY` alone. The comment above
  the level fields should say that the mix is a 0 to 1 balance.
- `Demo.tsx`: rename the state and both setter calls, and replace the Monitor
  `Fader` with `MonitorMix`.

- [x] **Step 4: Build the site** with `npm run build:site`. Expected: it
  type-checks and builds.

- [x] **Step 5: Check it in the browser** with `npm run serve`, at `/demo`:

- The slider starts at `Remote`. The middle reads `50 / 50` and the far end
  `Local`. Double-click returns it to `Remote`.
- The end labels stay inside the panel at 375 px wide.
- The setting survives a reload.
- In `localStorage`, under `webtrip.demo.settings.v2`, replace `monitorMix`
  with `"monitorVolume": 1` and reload: the mix is at `Remote` and the client
  name is kept. Set `"monitorMix": 5` and reload: the mix is at `Remote` and
  the page loads normally.
- Ask the user to check by ear in a connected session: moving from Remote to
  Local fades one into the other with no clicks or dip, and Output Volume
  scales both. Use headphones.

## Task 3: Docs

**Files:** `docs/audio-levels.md`, `docs/architecture.md`,
`docs/channel-model.md`, `AGENTS.md`, `crates/web/src/session.rs` (doc comments)

- [x] **Step 1: Update `docs/audio-levels.md`**

- Remove the monitor from the lists of amplitude values, the ranges table's
  faders, the "Faders" heading and the mute note.
- Add a "Mix" part under Amplitude Values: an `f32` from 0.0 (all remote) to
  1.0 (all local), default 0.0, stored and passed as that number. Give the
  equal-power formulas, the exact ends, the ramping of the two gains, and the
  same rejecting and clamping as other setters.
- Add a "Monitor mix" part under Human-Facing Controls: linear travel, a
  center mark, a readout as a remote / local split instead of dB, and
  double-click to reset to Remote.
- The output meter reads after the monitor mix and the output volume.
- Make the checklist's dB item say that a mix is shown as a split.

- [x] **Step 2: Update `AGENTS.md`**, Audio Levels: take the monitor out of the
  amplitude settings, and add one bullet for the mix with its range, its curve
  and the fact that people see a split rather than dB.

- [x] **Step 3: Update the diagrams.** In `docs/channel-model.md`, step ⑬
  becomes the remote and monitor signals, each times its mix gain, then times
  `output_volume`, ramped and never clamped. In `docs/architecture.md`, step ⑩
  says "apply monitor mix" in place of "mix with monitor". The list of
  live controls in `docs/channel-model.md` says "monitor mix". Where
  `docs/architecture.md` and `session.rs` describe audio with no connection,
  they say the output carries only your own capture, at the mix's local gain.

- [x] **Step 4: Verify**

`git grep -niE "monitor[ _]?(volume|level|fader)" -- docs AGENTS.md website/src crates ':!crates/api'`
should print nothing. Run `npm run build:site` and check that both diagrams
render under `/docs`.
