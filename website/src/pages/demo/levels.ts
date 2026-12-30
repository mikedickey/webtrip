// The UI side of docs/audio-levels.md: fader taper, trim snapping and dB
// readouts. Conversions and ranges come from the wasm module, so the demo
// never redefines them; everything here is display logic.
import type { WebtripModule } from "../../lib/webtrip";

/** A labelled point on a slider, in the slider's own units. */
export interface LevelMark {
  value: number;
  label: string;
}

export interface Levels {
  /** Fader marks: silence at the bottom, then the points of the taper. */
  faderMarks: readonly LevelMark[];
  /** Trim marks, in dB, from its bottom to its top. */
  trimMarks: readonly LevelMark[];
  /** Trim range, in dB. */
  trimMinDb: number;
  trimMaxDb: number;
  /** Meter scale, in dBFS. */
  meterMinDbfs: number;
  meterMaxDbfs: number;
  /** Linear maxima the engine accepts. */
  faderMax: number;
  inputGainMax: number;
  toDb: (amplitude: number) => number;
  toAmplitude: (db: number) => number;
  /** Fader position (0..1) for a linear level. */
  faderPosition: (amplitude: number) => number;
  /** Linear level for a fader position (0..1), snapped to 0.1 dB. */
  faderAmplitude: (position: number) => number;
  /** Trim setting in dB for a linear gain, snapped to the trim step. */
  trimDb: (amplitude: number) => number;
}

/** The trim's step, in dB. */
export const TRIM_STEP_DB = 0.5;

const TRIM_MARK_EVERY_DB = 12;

// Below this position a fader is at −∞ (silence).
const FADER_SILENT_BELOW = 0.05;

// The taper's breakpoints below the top, as [position, dB]; piecewise linear
// in dB between them. The top point, [1, faderMaxDb], comes from the engine.
const TAPER_BELOW_TOP: [number, number][] = [
  [FADER_SILENT_BELOW, -60],
  [0.25, -30],
  [0.5, -12],
  [0.75, 0],
];

const snap = (value: number, step: number) => Math.round(value / step) * step;

// Interpolate y at x along `points` (sorted by x), clamped to its ends.
function interpolate(points: [number, number][], x: number): number {
  if (x <= points[0][0]) return points[0][1];
  for (let i = 1; i < points.length; i++) {
    const [x1, y1] = points[i];
    if (x <= x1) {
      const [x0, y0] = points[i - 1];
      return y0 + ((y1 - y0) * (x - x0)) / (x1 - x0);
    }
  }
  return points[points.length - 1][1];
}

const cache = new WeakMap<WebtripModule, Levels>();

export function levelsFor(m: WebtripModule): Levels {
  const cached = cache.get(m);
  if (cached) return cached;
  const faderMaxDb = m.faderMaxDb();
  const taper: [number, number][] = [...TAPER_BELOW_TOP, [1, faderMaxDb]];
  const inverse = taper.map(([p, db]) => [db, p] as [number, number]);
  const toDb = (amplitude: number) => m.amplitudeToDb(amplitude);
  const toAmplitude = (db: number) => m.dbToAmplitude(db);
  const trimMinDb = m.inputTrimMinDb();
  const trimMaxDb = m.inputGainMaxDb();
  const levels: Levels = {
    // The bottom mark is silence, so it takes the place of the taper's first point.
    faderMarks: [
      { value: 0, label: formatMark(-Infinity) },
      ...taper.slice(1).map(([value, db]) => ({ value, label: formatMark(db) })),
    ],
    trimMarks: Array.from(
      { length: Math.floor((trimMaxDb - trimMinDb) / TRIM_MARK_EVERY_DB) + 1 },
      (_, i) => {
        const db = trimMinDb + i * TRIM_MARK_EVERY_DB;
        return { value: db, label: formatMark(db) };
      },
    ),
    trimMinDb,
    trimMaxDb,
    meterMinDbfs: m.meterMinDbfs(),
    meterMaxDbfs: m.meterMaxDbfs(),
    faderMax: toAmplitude(faderMaxDb),
    inputGainMax: toAmplitude(trimMaxDb),
    toDb,
    toAmplitude,
    faderPosition: (amplitude) => (amplitude <= 0 ? 0 : interpolate(inverse, toDb(amplitude))),
    faderAmplitude: (position) =>
      position < FADER_SILENT_BELOW ? 0 : toAmplitude(snap(interpolate(taper, position), 0.1)),
    trimDb: (amplitude) =>
      Math.min(trimMaxDb, Math.max(trimMinDb, snap(toDb(amplitude), TRIM_STEP_DB))),
  };
  cache.set(m, levels);
  return levels;
}

const MINUS = "−";

/** A dB value at the precision readouts show: one decimal place. */
export const roundDb = (db: number) => Math.round(db * 10) / 10;

/** A signed dB number with no unit: one decimal place, explicit sign, "−∞" for silence. */
export function formatSignedDb(db: number): string {
  if (db === -Infinity) return `${MINUS}∞`;
  const rounded = roundDb(db);
  if (rounded === 0) return "0.0";
  return `${rounded > 0 ? "+" : MINUS}${Math.abs(rounded).toFixed(1)}`;
}

/** `formatSignedDb` without a trailing ".0", for scale marks: "−12", "0", "+6" or "−∞". */
export const formatMark = (db: number) => formatSignedDb(db).replace(/\.0$/, "");

/** A dB readout: `formatSignedDb` plus the unit ("−∞" for silence has none). */
export function formatDb(db: number): string {
  const signed = formatSignedDb(db);
  return db === -Infinity ? signed : `${signed} dB`;
}
