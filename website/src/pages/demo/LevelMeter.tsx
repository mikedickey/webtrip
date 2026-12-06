import { useEffect, useRef } from "react";
import type { DemoEngine } from "../../lib/webtrip";
import { formatDb, formatSignedDb, levelsFor } from "./levels";

// Marks between the ends of the scale, which come from the engine.
const INNER_MARKS = [-48, -36, -24, -12, -6, -3, 0];
const WARM_DBFS = -12;
const HOT_DBFS = -3;

/**
 * Input level meter in dBFS (docs/audio-levels.md): sample peak with peak
 * hold, and a clip light that latches until the meter or peak readout is
 * clicked. Levels change every audio callback, so the meter is driven
 * imperatively at requestAnimationFrame rate through refs rather than React
 * state — re-rendering at 60fps would be wasted work.
 */
export default function LevelMeter({ engine, active }: { engine: DemoEngine; active: boolean }) {
  const fillRef = useRef<HTMLDivElement>(null);
  const peakRef = useRef<HTMLDivElement>(null);
  const clipRef = useRef<HTMLDivElement>(null);
  const peakDisplayRef = useRef<HTMLDivElement>(null);
  const peakValueRef = useRef<HTMLSpanElement>(null);

  const levels = levelsFor(engine.m);
  const { meterMinDbfs, meterMaxDbfs } = levels;
  const marks = [meterMinDbfs, ...INNER_MARKS, meterMaxDbfs];
  // Percent of the bar for a dBFS reading, clamped to the scale.
  const percent = (db: number) =>
    ((Math.min(Math.max(db, meterMinDbfs), meterMaxDbfs) - meterMinDbfs) / (meterMaxDbfs - meterMinDbfs)) * 100;
  const resetPeak = () => engine.params.resetInputPeak();

  useEffect(() => {
    const fill = fillRef.current!;
    const peak = peakRef.current!;
    const clip = clipRef.current!;
    const peakDisplay = peakDisplayRef.current!;
    const peakValue = peakValueRef.current!;

    if (!active) {
      fill.style.width = "0%";
      peak.classList.remove("active");
      peak.style.left = "0%";
      clip.classList.remove("clipping");
      peakValue.textContent = formatDb(-Infinity);
      peakDisplay.classList.remove("hot", "warm");
      return;
    }

    const { params } = engine;
    let frameId: number;
    const animate = () => {
      const db = levels.toDb(params.getInputLevel());
      const peakDb = levels.toDb(params.getInputPeak());

      fill.style.width = `${percent(db)}%`;
      peak.style.left = `${percent(peakDb)}%`;
      peak.classList.add("active");
      clip.classList.toggle("clipping", params.getInputClipped());

      peakValue.textContent = peakDb < meterMinDbfs ? formatDb(-Infinity) : formatSignedDb(peakDb);
      peakDisplay.classList.toggle("hot", peakDb >= HOT_DBFS);
      peakDisplay.classList.toggle("warm", peakDb >= WARM_DBFS && peakDb < HOT_DBFS);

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
        <div className="meter-container" onClick={resetPeak} title="Click to reset peak and clip">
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
