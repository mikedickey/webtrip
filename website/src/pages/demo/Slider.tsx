import { useId, type CSSProperties, type ReactNode } from "react";
import { formatDb, TRIM_STEP_DB, type LevelMark, type Levels } from "./levels";

interface SliderProps {
  label: string;
  min: number;
  max: number;
  step: number;
  value: number;
  /** The value at 0 dB, which gets a line. */
  unity: number;
  /** Labels under the slider. */
  marks: readonly LevelMark[];
  /** Formatted value (e.g. "+3.0 dB", "−∞"), which screen readers announce. */
  level: string;
  /** Shown next to the label in place of the level, e.g. "Muted". */
  display?: string;
  onChange: (value: number) => void;
  /** Double-click resets the control to its default. */
  onReset: () => void;
  /** Extra controls in the header, e.g. a mute button. */
  children?: ReactNode;
}

function Slider({ label, min, max, step, value, unity, marks, level, display = level, onChange, onReset, children }: SliderProps) {
  const id = useId();
  // Where a value sits along the travel (0..1); demo.css turns it into a position.
  const at = (v: number) => ({ "--fraction": (v - min) / (max - min) }) as CSSProperties;
  return (
    <div className="slider-group">
      <div className="slider-header">
        <label className="slider-label" htmlFor={id}>{label}</label>
        {children}
        <span className="slider-value">{display}</span>
      </div>
      <div className="fader">
        <span aria-hidden className="fader-slot">
          <span className="fader-fill" style={at(value)} />
        </span>
        <span aria-hidden className="fader-unity" style={at(unity)} />
        {marks.map((mark) => (
          <span key={mark.value} aria-hidden className="fader-mark" style={at(mark.value)}>
            {mark.label}
          </span>
        ))}
        <input
          id={id}
          type="range"
          className="fader-input"
          min={min}
          max={max}
          step={step}
          value={value}
          aria-valuetext={level}
          onChange={(e) => onChange(parseFloat(e.target.value))}
          onDoubleClick={onReset}
        />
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
      unity={levels.faderPosition(1)}
      marks={levels.faderMarks}
      level={formatDb(levels.toDb(value))}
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
      unity={0}
      marks={levels.trimMarks}
      level={formatDb(levels.trimDb(value))}
      display={muted ? "Muted" : undefined}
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
