# Audio Levels: Samples, Gain and Meters

This document is the standard for how WebTrip represents audio samples, how
it changes their amplitude (gain, volume), how it balances signals (the
monitor mix), how people control both, and how levels are shown. Every part of
WebTrip follows it: the Rust crates, the JavaScript API, the demo, and
anything persisted. The controls are modeled on the ones in DAWs and digital
mixers, so they behave the way musicians and engineers already expect.

The short version:

| Concern | Representation |
|---|---|
| Samples | `f32`, full scale = ±1.0 |
| Amplitude values (gain, volume) in code, APIs and storage | `f32` linear multiplier: 0.0 = silence, 1.0 = no change |
| Mix values (the monitor mix) in code, APIs and storage | `f32` balance: 0.0 = all remote, 1.0 = all local |
| Amplitude controls people see | dB |
| Mix controls people see | remote / local split |
| Meters people see | dBFS, sample peak |

---

## Table of Contents

1. [Samples](#samples)
2. [Amplitude Values](#amplitude-values)
3. [Human-Facing Controls](#human-facing-controls)
4. [Meters](#meters)
5. [Conversions](#conversions)
6. [Checklist](#checklist)

---

## Samples

**A sample is an `f32`, normalized so that ±1.0 is full scale.** That holds
for every buffer, queue, ring, jitter-buffer slot, API and anything stored.
Web Audio already delivers and expects `f32`, so in the browser this costs
nothing. Don't convert to another type and back as an optimization.

Calculations may use `f64` inside a function where the precision matters:
for example, sums of squares for RMS, or filter coefficients. The samples a
function stores or passes on are `f32`.

There are two exceptions, and conversion code exists only inside them:

- **The JackTrip wire codec** (`crates/core/src/network/protocol.rs`). JackTrip
  sends **integer PCM** at the bit depth the peer negotiates in the packet
  header: 8, 16 (the default) or 24 bits. The 32-bit setting sends `f32`
  unchanged. Encoding from and decoding to `f32` happens in the codec and
  nowhere else.
- **Audio file formats.** Reading or writing a file converts between `f32`
  and the file's sample format at the file boundary.

### Values above full scale

Inside WebTrip, an `f32` sample above 1.0 is not an error. It is headroom.
Signals may exceed ±1.0 between stages, and **nothing clips them except
where they become fixed-point**:

- the wire encoder, at 8, 16 or 24 bits;
- a file writer for an integer format;
- the audio device. The browser or operating system clips the output, so
  WebTrip doesn't.

Gain, mixing and monitoring stages never clamp. A clamp in one of them would
make 1.0 something other than a no-op (see below). It would also hide the
overload from the meters, which then couldn't report it.

---

## Amplitude Values

An **amplitude value** is any setting that scales a signal: input gain,
output volume, a send level, a per-participant level. Each
one is:

- **A single `f32` linear multiplier.** Each sample is multiplied by it.
- **Exactly 0.0 for silence.** A value of 0.0 must produce exact zeros, not a
  very quiet signal.
- **Exactly 1.0 for no change.** At 1.0 the output is bit-for-bit equal to the
  input.
- **Finite and ≥ 0.** APIs reject NaN, infinities and negative values. Polarity
  inversion, if WebTrip ever needs it, is a separate setting, not a negative
  gain.
- **Capped at the control's maximum** (see the table below). APIs clamp
  values above the maximum to the maximum.

**Integers are never used for amplitude.** That rules out percentages,
0–1000 fixed-point values and dB×100. Sharing a value with the audio thread
is no exception: store the `f32`'s bits in an `AtomicU32`
(`f32::to_bits` / `f32::from_bits`). It is just as lock-free as an integer
and loses no precision.

**APIs and persistence carry the linear `f32`.** This covers JavaScript and
Rust APIs, `localStorage`, JSON, and database columns (`real`/`float4`).
They never carry dB or percent. In JSON the value is a plain number, written
from the `f32`.

### Mute

**Input mute is a separate engine flag** (`setInputMuted` / `getInputMuted` on
`AudioParams`), not “gain = 0.0”. While muted, the engine still applies the
trim, updates the input meters from the post-gain capture, then zeroes the
capture path (network send and local monitor of the capture) so the hub keeps
receiving timed silent packets. The trim setting is left unchanged; unmute
restores the audible path without rewriting gain.

The output fader still reaches silence at 0.0 — that is a level, not a mute
switch.

### Mix

The **monitor mix** (`setMonitorMix` / `getMonitorMix`) sets the balance
between what the other players send (remote) and your own capture (local). It
is not a multiplier. It is an `f32` from 0.0 (all remote, the default) to 1.0
(all local), stored and passed as that number. The engine turns it into two
gains on an equal-power curve, then applies the output volume to the result:

```text
remote_gain = cos(mix · π/2)
local_gain  = sin(mix · π/2)
output      = (remote × remote_gain + local × local_gain) × output_volume
```

- **Loudness stays about even** as the mix moves, because the squares of the
  two gains always sum to 1. At 0.5 both are about 0.707 (−3 dB).
- **The ends are exact.** 0.0 gives gains of exactly 1 and 0, and 1.0 gives
  exactly 0 and 1. The silent side is skipped rather than multiplied by 0, so
  a NaN or infinite sample on it can't reach the output.
- **The two gains ramp**, not the mix value: each goes linearly from its old
  value to its new one across a block, as described in
  [Smoothing](#smoothing).
- **The setter follows the same rules as the others.** It rejects NaN,
  infinities and negative values, and clamps values above 1.0 to 1.0.

### Smoothing

Jumping instantly from one multiplier to another produces an audible click
("zipper noise"). When an amplitude value changes, the audio thread ramps
linearly from the old value to the new one across the next processing
block, then holds the new value. At steady state the operation is still a
plain multiply. The ramp ends exactly on the new value, so a ramp to 0.0
ends in exact silence and a ramp to 1.0 ends as a true no-op.

### Ranges

| Control | Kind | Range (dB) | Range (linear) | Default |
|---|---|---|---|---|
| Input gain | trim | −24 … +24 | 0.0631 … 15.85 (API also accepts 0.0) | 0 dB (1.0) |
| Input mute | mute switch | muted / unmuted | `true` / `false` | unmuted |
| Output volume | fader | −∞ … +6 | 0.0 … 1.995 | 0 dB (1.0) |

The monitor mix has no dB range. It runs from 0.0 to 1.0 and defaults to 0.0
(see [Mix](#mix)).

The engine enforces only `0.0 ≤ value ≤ maximum`. The −24 dB floor on input
gain belongs to the trim control people use. An API caller may set any value
in range.

These ranges follow common practice. Logic, Ableton Live and Cubase faders
top out at +6 dB. Input trim on DAWs and digital mixers is typically around
±18 to ±24 dB.

---

## Human-Facing Controls

People hear loudness roughly logarithmically: doubling a sample's value
(+6 dB) doesn't sound twice as loud. **Every amplitude control a person
adjusts is in dB.** The UI converts dB to the linear value when it sends to an
API or stores, and converts back when it reads. Persisted settings and API
calls never carry dB.

### Faders (output and other levels)

A fader works like a DAW channel fader:

- The range is −∞ … +6 dB. The bottom of the travel is −∞ dB, i.e. 0.0.
- 0 dB (unity) sits three-quarters of the way up, so there is fine control
  near unity and room for boost above it.
- The taper is piecewise linear in dB between these breakpoints:

  | Position | 0 | 0.05 | 0.25 | 0.50 | 0.75 | 1.00 |
  |---|---|---|---|---|---|---|
  | dB | −∞ | −60 | −30 | −12 | 0 | +6 |

  Between positions 0 and 0.05 the fader snaps to −∞.
- The readout shows dB to one decimal place with an explicit sign
  (`+3.0 dB`, `0.0 dB`, `−12.5 dB`), and `−∞` at the bottom.
- Double-clicking the fader resets it to its default.

### Trim (input gain)

Input gain works like the trim or pre-gain on a DAW or digital mixer
channel:

- It is linear in dB from −24 to +24 dB, centered on 0 dB, in 0.5 dB steps.
- It doesn't reach −∞. A separate **mute** button calls `setInputMuted`
  and leaves the trim's setting alone, including after a reload.
- The readout format is the same as the fader's. When muted it says `Muted`.
- The trim can still be moved while muted; the meters keep reflecting the
  current trim, and unmuting restores the audible path at that setting.
- Double-clicking the trim resets it to 0 dB.

### Monitor mix

The monitor mix is a balance between two signals, so it isn't shown in dB:

- Its travel is linear from 0.0 (Remote) to 1.0 (Local) in steps of 0.01, with
  a line at the center.
- The readout shows the position as a remote / local split (`70 / 30`), and
  says `Remote` or `Local` at the ends. The split is the slider's position, not
  the two gains.
- Double-clicking the slider resets it to Remote.

### Display precision

Converting dB → linear → dB in `f32` doesn't return exactly the starting
value (−6 dB may come back as −6.0000002). Displays round to one decimal
place. Controls snap to their step size. They never show the raw value.

---

## Meters

**Meters show dBFS: decibels relative to full scale, where 0 dBFS is a
sample of ±1.0.**

- **They measure sample peak, per channel.** A channel's level is the largest
  absolute sample value seen on it since its last update.
  This matches the default input meters in DAWs. A meter that measures
  anything else (RMS, LUFS) must say so in its label, e.g. "RMS".
- **Two streams are metered, on `AudioParams`,** and they share no state:
  - *Input* reads the capture after input gain and before mute. When it is sent
    with fewer channels than it was captured with, the meter reads the mixdown:
    a stereo capture sent as mono is one channel, at the level of the average.
    A channel that clips before the mixdown lights the clip indicator only if
    the average reaches full scale too.
  - *Output* reads the final mix sent to the output device: peer stream and
    monitor, after the monitor mix and the output volume.
- **Each channel has its own level, peak hold and clip latch.** The input
  methods are below; the output ones have `Output` in place of `Input`.

  | Reading | One channel (counted from 0) | Whole stream |
  |---|---|---|
  | Bar level | `getInputChannelLevel(ch)` | `getInputLevel()`: loudest channel |
  | Peak hold | `getInputChannelPeak(ch)` | `getInputPeak()`: highest channel |
  | Clip latch | `getInputChannelClipped(ch)` | `getInputClipped()`: any channel |
  | Reset peak and clip | | `resetInputPeak()`: every channel |

  `getInputMeterChannels()` is the stream's current channel count (0 before
  audio first runs). It follows the device and the connection, so read it each
  time you draw. A channel that goes away loses its reading and clip latch.
- **They report linear amplitude.** The engine publishes meter readings as
  `f32` linear amplitudes, like every other amplitude in an API. The UI
  converts them to dBFS for display.
- **Ballistics:**
  - The bar rises instantly and falls back at 20 dB per second.
  - A peak-hold marker holds the highest reading for 1.5 s, then falls at the
    same rate.
  - The audio thread derives both rates from elapsed time (frames ÷ sample
    rate), not from a count of callbacks.
  - Readings below −120 dBFS are set to exactly 0.0 (−∞), so a falling meter
    never decays into subnormal floats.
  - Readings stop at +60 dBFS, so an infinite sample from a peer can't hold a
    meter up forever.
- **The clip indicator** lights when any sample's magnitude reaches 1.0
  (0 dBFS). Each channel has its own. It latches until the user resets it by
  clicking the stream's bars or peak readout, which clears every channel of
  that stream and its peak hold.
- **Layout:** one bar per channel, a hairline apart, over a single dBFS scale
  however many bars there are.
- **Scale:** −60 dBFS to +6 dBFS. The space above 0 exists because WebTrip's
  `f32` signal can legitimately exceed full scale before the device or wire
  clips it. Readings below −60 dBFS show as `−∞`.
- **Readout:** the stream's highest held peak in dBFS to one decimal place,
  `−∞` below the scale.
- **Zones:** a meter's colors say what a reading means, so users don't
  need to know which dBFS values are good. The bar's colors are pinned to
  dBFS positions, and a faint strip shows them before any signal arrives. The
  readout takes the zone's color and names it, so color is never the only cue.

  | Zone | Peak (dBFS) | Meaning |
  |---|---|---|
  | quiet | below −30 | noise floor will dominate; on an input, raise the trim |
  | low | −30 to −18 | usable, could be hotter |
  | good | −18 to −6 | target: headroom for louder moments |
  | hot | −6 to 0 | little headroom |
  | clip | 0 and above | at or over full scale |

---

## Conversions

Amplitude and dB convert with the amplitude (field-quantity) formulas, not
the power ones:

```text
dB        = 20 · log10(amplitude)      amplitude 0.0 → −∞ dB
amplitude = 10 ^ (dB / 20)             −∞ dB → 0.0
```

There is one implementation of each conversion:
`webtrip_core::audio::level::{db_to_amplitude, amplitude_to_db}`. JavaScript
gets the same code as `dbToAmplitude` / `amplitudeToDb`, so the UI doesn't
need a TypeScript copy. The ranges in this document are exported the same way
(`level::FADER_MAX_DB` etc. in Rust; `faderMaxDb()` etc. in JavaScript). Fader taper code (position ↔ dB) is UI
code and lives with the UI's controls.

The conversions handle the ends of the scale exactly: 0.0 becomes −∞ dB,
−∞ dB becomes 0.0, and 0 dB becomes exactly 1.0. Clamping to a display range
is the display's job, not the conversion's.

---

## Checklist

When you add or change anything that touches amplitude:

- [ ] Samples are `f32` everywhere except inside the wire codec or a file
      format reader/writer.
- [ ] The amplitude setting is an `f32` linear multiplier, shared with the
      audio thread as `f32` bits in an `AtomicU32`.
- [ ] 0.0 produces exact silence and 1.0 is bit-for-bit transparent. Neither
      the gain stage nor anything after it clamps to ±1.0.
- [ ] The setter rejects non-finite and negative values and clamps to the
      control's maximum.
- [ ] Changes ramp across one block.
- [ ] APIs and persisted settings carry the linear value. The UI shows and
      edits dB, using a fader or trim as described above. A mix is shown as a
      split instead.
- [ ] Meters publish linear sample peak. The UI draws dBFS from −60 to +6 with
      peak hold and a latching clip indicator.
- [ ] dB conversion uses the shared helpers.
