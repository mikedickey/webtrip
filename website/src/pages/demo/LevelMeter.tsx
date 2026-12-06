import { useEffect, useRef, type CSSProperties } from "react";
import type { DemoEngine } from "../../lib/webtrip";
import { formatDb, formatSignedDb, levelsFor, roundDb } from "./levels";

// Marks between the ends of the scale, which come from the engine.
const INNER_MARKS = [-48, -36, -24, -12, -6, -3, 0];

/**
 * What a sample-peak reading means for an input, from `from` dBFS up to the
 * next zone. Peaks in the target band leave room for louder moments without
 * the noise floor dominating. One table drives the bar colors, the readout
 * and its label (docs/audio-levels.md#meters).
 */
const ZONES = [
  { key: "quiet", from: -Infinity, color: "#64748b", label: "quiet" },
  { key: "low", from: -30, color: "#38a3c8", label: "low" },
  { key: "target", from: -18, color: "#22c55e", label: "good" },
  { key: "hot", from: -6, color: "#f59e0b", label: "hot" },
  { key: "over", from: 0, color: "#ef4444", label: "clip" },
] as const;

const zoneFor = (db: number) => [...ZONES].reverse().find((z) => db >= z.from) ?? ZONES[0];

/**
 * Input level meter in dBFS (docs/audio-levels.md): sample peak with peak
 * hold, and a clip light that latches until the meter or peak readout is
 * clicked. Levels change every audio callback, so the meter is driven
 * imperatively at requestAnimationFrame rate through refs rather than React
 * state — re-rendering at 60fps would be wasted work.
 */
const CLIP_EMPTY = "inset(0 100% 0 0)";

export default function LevelMeter({ engine, active }: { engine: DemoEngine; active: boolean }) {
  const fillRef = useRef<HTMLDivElement>(null);
  const peakRef = useRef<HTMLDivElement>(null);
  const clipRef = useRef<HTMLDivElement>(null);
  const peakDisplayRef = useRef<HTMLDivElement>(null);
  const peakValueRef = useRef<HTMLSpanElement>(null);
  const peakZoneRef = useRef<HTMLSpanElement>(null);

  const levels = levelsFor(engine.m);
  const { meterMinDbfs, meterMaxDbfs } = levels;
  const marks = [meterMinDbfs, ...INNER_MARKS, meterMaxDbfs];
  // Percent of the bar for a dBFS reading, clamped to the scale.
  const percent = (db: number) =>
    ((Math.min(Math.max(db, meterMinDbfs), meterMaxDbfs) - meterMinDbfs) / (meterMaxDbfs - meterMinDbfs)) * 100;
  // Hard color stops at each zone's lower edge, pinned to dBFS positions.
  const zoneGradient = `linear-gradient(90deg, ${ZONES.map((z, i) => {
    const start = i === 0 ? 0 : percent(z.from);
    const end = i + 1 < ZONES.length ? percent(ZONES[i + 1].from) : 100;
    return `${z.color} ${start}%, ${z.color} ${end}%`;
  }).join(", ")})`;
  const resetPeak = () => engine.params.resetInputPeak();

  useEffect(() => {
    const fill = fillRef.current!;
    const peak = peakRef.current!;
    const clip = clipRef.current!;
    const peakDisplay = peakDisplayRef.current!;
    const peakValue = peakValueRef.current!;
    const peakZone = peakZoneRef.current!;

    if (!active) {
      fill.style.clipPath = CLIP_EMPTY;
      peak.classList.remove("active");
      peak.style.left = "0%";
      clip.classList.remove("clipping");
      peakValue.textContent = formatDb(-Infinity);
      peakDisplay.dataset.zone = "";
      peakZone.textContent = "";
      return;
    }

    const { params } = engine;
    let frameId: number;
    const animate = () => {
      const db = levels.toDb(params.getInputLevel());
      const peakDb = levels.toDb(params.getInputPeak());

      fill.style.clipPath = `inset(0 ${100 - percent(db)}% 0 0)`;
      peak.style.left = `${percent(peakDb)}%`;
      peak.classList.add("active");
      clip.classList.toggle("clipping", params.getInputClipped());

      peakValue.textContent = peakDb < meterMinDbfs ? formatDb(-Infinity) : formatSignedDb(peakDb);
      // Below the scale the readout shows −∞, which has no zone to name.
      // Classify the number as displayed so the digits and label agree at a
      // zone edge (a −0.04 peak reads "0.0", so it is "clip", not "hot").
      const zone = peakDb < meterMinDbfs ? null : zoneFor(roundDb(peakDb));
      peakDisplay.dataset.zone = zone?.key ?? "";
      peakZone.textContent = zone?.label ?? "";

      frameId = requestAnimationFrame(animate);
    };
    frameId = requestAnimationFrame(animate);
    return () => cancelAnimationFrame(frameId);
    // `levels` and `percent` derive from `engine` alone.
  }, [engine, active]);

  return (
    <div className="control-group">
      <div className="meter-header">
        <label className="label">Level (dBFS)</label>
        <div className="peak-db-display" ref={peakDisplayRef} onClick={resetPeak} title="Click to reset peak and clip">
          <span className="peak-label">PEAK</span>
          <span className="peak-zone" ref={peakZoneRef} />
          <span className="peak-value" ref={peakValueRef}>
            {formatDb(-Infinity)}
          </span>
        </div>
      </div>
      <div className="meter-wrapper">
        <div className="scale-markers">
          {marks.map((db) => (
            <div
              key={db}
              className={`scale-marker${db === 0 ? " unity" : ""}`}
              style={{ left: `${percent(db)}%` }}
            >
              <span className="marker-label">{db > 0 ? `+${db}` : db}</span>
            </div>
          ))}
        </div>
        <div className="meter-container" style={{ "--zones": zoneGradient } as CSSProperties} onClick={resetPeak} title="Click to reset peak and clip">
          <div className="meter-segments">
            {Array.from({ length: meterMaxDbfs - meterMinDbfs }, (_, i) => (
              <div key={i} className="meter-segment" />
            ))}
          </div>
          <div className="meter-fill" ref={fillRef} />
          <div className="peak-indicator" ref={peakRef} />
          <div className="clip-indicator" ref={clipRef} />
        </div>
      </div>
    </div>
  );
}
