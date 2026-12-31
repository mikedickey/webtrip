//! Conversions between linear amplitude and decibels, and the ranges of
//! WebTrip's amplitude controls and meters.
//!
//! These are the only implementations of the conversions; JavaScript gets the
//! same functions (and the range constants, as functions) through the wasm
//! exports. See `docs/audio-levels.md` for the standard they implement.

#[cfg(feature = "wasm")]
use wasm_bindgen::prelude::*;

/// Top of the input trim, in dB. Also the engine's limit on input gain.
pub const INPUT_GAIN_MAX_DB: f32 = 24.0;
/// Bottom of the input trim control people use, in dB. The engine does not
/// enforce it: an API caller may set any gain from 0.0 up to the maximum, and
/// the trim's mute button sets 0.0.
pub const INPUT_TRIM_MIN_DB: f32 = -24.0;
/// Top of every fader (e.g. output volume), in dB.
pub const FADER_MAX_DB: f32 = 6.0;
/// Bottom of the meter scale, in dBFS. Lower readings show as −∞.
pub const METER_MIN_DBFS: f32 = -60.0;
/// Top of the meter scale, in dBFS: headroom above full scale, which the `f32`
/// signal may exceed before the wire or the device clips it.
pub const METER_MAX_DBFS: f32 = 6.0;

/// Convert decibels to a linear amplitude: `10^(dB/20)`.
///
/// −∞ dB gives exactly 0.0 and 0 dB gives exactly 1.0. No range is applied.
#[cfg_attr(feature = "wasm", wasm_bindgen(js_name = dbToAmplitude))]
pub fn db_to_amplitude(db: f32) -> f32 {
    if db == 0.0 {
        1.0
    } else if db == f32::NEG_INFINITY {
        0.0
    } else {
        10.0_f32.powf(db / 20.0)
    }
}

/// Convert a linear amplitude to decibels: `20·log10(amplitude)`.
///
/// 0.0 (or anything ≤ 0) gives −∞, and 1.0 gives exactly 0 dB. No range is
/// applied: clamping to a scale is the display's job.
#[cfg_attr(feature = "wasm", wasm_bindgen(js_name = amplitudeToDb))]
pub fn amplitude_to_db(amplitude: f32) -> f32 {
    if amplitude <= 0.0 {
        f32::NEG_INFINITY
    } else {
        // log10(1.0) is exactly 0.0, so unity needs no special case.
        20.0 * amplitude.log10()
    }
}

/// The largest linear input gain the engine accepts ([`INPUT_GAIN_MAX_DB`]).
pub fn input_gain_max() -> f32 {
    db_to_amplitude(INPUT_GAIN_MAX_DB)
}

/// The largest linear fader level the engine accepts ([`FADER_MAX_DB`]).
pub fn fader_max() -> f32 {
    db_to_amplitude(FADER_MAX_DB)
}

/// The `(remote, local)` gains for a monitor mix from 0.0 (all remote) to 1.0
/// (all local), on an equal-power curve: overall loudness stays about even as
/// the mix moves.
///
/// The ends are exactly `(1.0, 0.0)` and `(0.0, 1.0)`; `cos(π/2)` in `f32` is
/// not exactly 0.
pub(crate) fn monitor_mix_gains(mix: f32) -> (f32, f32) {
    if mix <= 0.0 {
        (1.0, 0.0)
    } else if mix >= 1.0 {
        (0.0, 1.0)
    } else {
        let (local, remote) = (mix * std::f32::consts::FRAC_PI_2).sin_cos();
        (remote, local)
    }
}

/// JavaScript access to the range constants, which wasm-bindgen cannot export
/// as values. Each returns the constant of the same name.
#[cfg(feature = "wasm")]
mod js {
    use super::*;

    /// [`INPUT_GAIN_MAX_DB`].
    #[wasm_bindgen(js_name = inputGainMaxDb)]
    pub fn input_gain_max_db() -> f32 {
        INPUT_GAIN_MAX_DB
    }

    /// [`INPUT_TRIM_MIN_DB`].
    #[wasm_bindgen(js_name = inputTrimMinDb)]
    pub fn input_trim_min_db() -> f32 {
        INPUT_TRIM_MIN_DB
    }

    /// [`FADER_MAX_DB`].
    #[wasm_bindgen(js_name = faderMaxDb)]
    pub fn fader_max_db() -> f32 {
        FADER_MAX_DB
    }

    /// [`METER_MIN_DBFS`].
    #[wasm_bindgen(js_name = meterMinDbfs)]
    pub fn meter_min_dbfs() -> f32 {
        METER_MIN_DBFS
    }

    /// [`METER_MAX_DBFS`].
    #[wasm_bindgen(js_name = meterMaxDbfs)]
    pub fn meter_max_dbfs() -> f32 {
        METER_MAX_DBFS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The ends of the scale must be exact in both directions: 0.0 is silence
    /// (not a very quiet signal) and 0 dB must be a bit-for-bit no-op.
    #[test]
    fn conversions_are_exact_at_silence_and_unity() {
        assert_eq!(db_to_amplitude(0.0), 1.0);
        assert_eq!(db_to_amplitude(f32::NEG_INFINITY), 0.0);
        assert_eq!(amplitude_to_db(1.0), 0.0);
        assert_eq!(amplitude_to_db(0.0), f32::NEG_INFINITY);
        assert_eq!(amplitude_to_db(-0.5), f32::NEG_INFINITY);
    }

    /// Amplitude (20·log10), not power (10·log10): +6.02 dB doubles the
    /// amplitude. Checked on both sides of unity, and unclamped beyond the
    /// meter and fader ranges.
    #[test]
    fn conversions_use_the_amplitude_formula_on_both_sides_of_unity() {
        for (db, amplitude) in [(-120.0_f32, 1e-6_f32), (-6.0206, 0.5), (6.0206, 2.0), (40.0, 100.0)] {
            assert!((db_to_amplitude(db) - amplitude).abs() / amplitude < 1e-4, "{db} dB");
            assert!((amplitude_to_db(amplitude) - db).abs() < 1e-3, "{amplitude}");
        }
    }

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
}
