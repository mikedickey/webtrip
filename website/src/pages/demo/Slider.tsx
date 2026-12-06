import type { CSSProperties, ReactNode } from "react";
import { formatDb, formatSignedDb, TRIM_STEP_DB, type Levels } from "./levels";

interface SliderProps {
  label: string;
  min: number;
  max: number;
  step: number;
  value: number;
  /** Labels at each end of the track. */
  minLabel: string;
  maxLabel: string;
  /** Formatted value shown next to the label (e.g. "+3.0 dB", "−∞"). */
  display: string;
  onChange: (value: number) => void;
  /** Double-click resets the control to its default. */
  onReset: () => void;
  /** Extra controls in the header, e.g. a mute button. */
  children?: ReactNode;
}

function Slider({ label, min, max, step, value, minLabel, maxLabel, display, onChange, onReset, children }: SliderProps) {
  const fill = ((value - min) / (max - min)) * 100;
  return (
    <div className="slider-group">
      <div className="slider-header">
        <label className="slider-label">{label}</label>
        {children}
        <span className="slider-value">{display}</span>
      </div>
      <div className="slider-wrapper">
        <span className="slider-bound">{minLabel}</span>
        <input
          type="range"
          className="gain-slider"
          min={min}
          max={max}
          step={step}
          value={value}
          style={{ "--slider-fill": `${fill}%` } as CSSProperties}
          onChange={(e) => onChange(parseFloat(e.target.value))}
          onDoubleClick={onReset}
        />
        <span className="slider-bound">{maxLabel}</span>
      </div>
    </div>
  );
}

interface LevelControlProps {
  label: string;
  levels: Levels;
  /** Linear amplitude. */
  value: number;
  /** Linear amplitude restored by a double-click. */
  defaultValue: number;
  /** Receives a linear amplitude. */
  onChange: (value: number) => void;
}

/** A DAW-style fader: −∞ … +6 dB, unity at three-quarters of the travel. */
export function Fader({ label, levels, value, defaultValue, onChange }: LevelControlProps) {
  return (
    <Slider
      label={label}
      min={0}
      max={1}
      step={0.001}
      value={levels.faderPosition(value)}
      minLabel={formatDb(-Infinity)}
      maxLabel={formatSignedDb(levels.faderMaxDb)}
      display={formatDb(levels.toDb(value))}
      onChange={(position) => onChange(levels.faderAmplitude(position))}
      onReset={() => onChange(defaultValue)}
    />
  );
}

interface TrimProps extends LevelControlProps {
  muted: boolean;
  onToggleMute: () => void;
}

/**
 * An input trim: ±24 dB in 0.5 dB steps, with a mute button. `value` is the
 * trim setting, which muting leaves untouched.
 */
export function Trim({ label, levels, value, defaultValue, onChange, muted, onToggleMute }: TrimProps) {
  return (
    <Slider
      label={label}
      min={levels.trimMinDb}
      max={levels.trimMaxDb}
      step={TRIM_STEP_DB}
      value={levels.trimDb(value)}
      minLabel={formatSignedDb(levels.trimMinDb)}
      maxLabel={formatSignedDb(levels.trimMaxDb)}
      display={muted ? "Muted" : formatDb(levels.trimDb(value))}
      onChange={(db) => onChange(levels.toAmplitude(db))}
      onReset={() => onChange(defaultValue)}
    >
      <button
        type="button"
        className={`toggle-btn-compact mute-btn${muted ? " active" : ""}`}
        aria-pressed={muted}
        onClick={onToggleMute}
      >
        Mute
      </button>
    </Slider>
  );
}
