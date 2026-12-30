import { useEffect, useRef, useState, type CSSProperties } from "react";
import type { AudioParams, DemoEngine } from "../../lib/webtrip";
import { formatDb, formatSignedDb, levelsFor, roundDb, type Levels } from "./levels";

// Marks between the ends of the scale, which come from the engine.
const INNER_MARKS = [-48, -36, -24, -12, -6, -3, 0];

/**
 * What a sample-peak reading means, from `from` dBFS up to the next zone.
 * Peaks in the target band leave room for louder moments without the noise
 * floor dominating. One table drives the bar colors, the readout and its label
 * (docs/audio-levels.md#meters).
 */
const ZONES = [
  { key: "quiet", from: -Infinity, color: "#64748b", label: "quiet" },
  { key: "low", from: -30, color: "#38a3c8", label: "low" },
  { key: "target", from: -18, color: "#22c55e", label: "good" },
  { key: "hot", from: -6, color: "#f59e0b", label: "hot" },
  { key: "over", from: 0, color: "#ef4444", label: "clip" },
] as const;

const zoneFor = (db: number) => [...ZONES].reverse().find((z) => db >= z.from) ?? ZONES[0];

/** One metered stream: its name and how to read it from the engine. */
interface Stream {
  label: string;
  channels: (p: AudioParams) => number;
  level: (p: AudioParams, channel: number) => number;
  peak: (p: AudioParams, channel: number) => number;
  clipped: (p: AudioParams, channel: number) => boolean;
  loudestPeak: (p: AudioParams) => number;
  reset: (p: AudioParams) => void;
}

const INPUT: Stream = {
  label: "Input",
  channels: (p) => p.getInputMeterChannels(),
  level: (p, ch) => p.getInputChannelLevel(ch),
  peak: (p, ch) => p.getInputChannelPeak(ch),
  clipped: (p, ch) => p.getInputChannelClipped(ch),
  loudestPeak: (p) => p.getInputPeak(),
  reset: (p) => p.resetInputPeak(),
};

const OUTPUT: Stream = {
  label: "Output",
  channels: (p) => p.getOutputMeterChannels(),
  level: (p, ch) => p.getOutputChannelLevel(ch),
  peak: (p, ch) => p.getOutputChannelPeak(ch),
  clipped: (p, ch) => p.getOutputChannelClipped(ch),
  loudestPeak: (p) => p.getOutputPeak(),
  reset: (p) => p.resetOutputPeak(),
};

/** Percent of the bar for a dBFS reading, clamped to the scale. */
const percentOf = ({ meterMinDbfs, meterMaxDbfs }: Levels, db: number) =>
  ((Math.min(Math.max(db, meterMinDbfs), meterMaxDbfs) - meterMinDbfs) / (meterMaxDbfs - meterMinDbfs)) * 100;

/** Hard color stops at each zone's lower edge, pinned to dBFS positions. */
const zoneGradient = (levels: Levels) =>
  `linear-gradient(90deg, ${ZONES.map((z, i) => {
    const start = percentOf(levels, z.from);
    const end = i + 1 < ZONES.length ? percentOf(levels, ZONES[i + 1].from) : 100;
    return `${z.color} ${start}%, ${z.color} ${end}%`;
  }).join(", ")})`;

/**
 * Run `draw` every animation frame while `active`, and `clear` whenever it is
 * not. Levels change every audio callback, so meters are drawn through refs
 * rather than React state: re-rendering at 60fps would be wasted work.
 */
function useMeterFrames(active: boolean, draw: () => void, clear: () => void) {
  const callbacks = useRef({ draw, clear });
  useEffect(() => {
    callbacks.current = { draw, clear };
  });
  useEffect(() => {
    if (!active) {
      callbacks.current.clear();
      return;
    }
    let frameId: number;
    const animate = () => {
      callbacks.current.draw();
      frameId = requestAnimationFrame(animate);
    };
    frameId = requestAnimationFrame(animate);
    return () => cancelAnimationFrame(frameId);
  }, [active]);
}

interface StreamProps {
  engine: DemoEngine;
  active: boolean;
  stream: Stream;
}

/** One channel's bar: level, peak-hold marker and latching clip light. */
function ChannelBar({ engine, active, stream, channel }: StreamProps & { channel: number }) {
  const fillRef = useRef<HTMLDivElement>(null);
  const peakRef = useRef<HTMLDivElement>(null);
  const clipRef = useRef<HTMLDivElement>(null);
  const levels = levelsFor(engine.m);

  const show = (level: number, peak: number, clipped: boolean) => {
    fillRef.current!.style.clipPath = `inset(0 ${100 - percentOf(levels, levels.toDb(level))}% 0 0)`;
    peakRef.current!.style.left = `${percentOf(levels, levels.toDb(peak))}%`;
    clipRef.current!.classList.toggle("clipping", clipped);
  };
  useMeterFrames(
    active,
    () => {
      const { params } = engine;
      show(stream.level(params, channel), stream.peak(params, channel), stream.clipped(params, channel));
    },
    () => show(0, 0, false),
  );

  return (
    <div className="meter-bar">
      <div className="meter-fill" ref={fillRef} />
      <div className={`peak-indicator${active ? " active" : ""}`} ref={peakRef} />
      <div className="clip-indicator" ref={clipRef} />
    </div>
  );
}

/**
 * A stream's name, loudest-channel peak readout and one bar per channel.
 * `idleChannels` is how many bars to show until the engine reports a count.
 */
function StreamMeter({ engine, active, stream, idleChannels }: StreamProps & { idleChannels: number }) {
  const displayRef = useRef<HTMLDivElement>(null);
  const valueRef = useRef<HTMLSpanElement>(null);
  const zoneRef = useRef<HTMLSpanElement>(null);
  const [metered, setMetered] = useState(0);
  const levels = levelsFor(engine.m);
  const channels = (active && metered) || idleChannels;

  const show = (peak: number) => {
    const db = levels.toDb(peak);
    // Below the scale the readout shows −∞, which has no zone to name.
    // Classify the number as displayed so the digits and label agree at a
    // zone edge (a −0.04 peak reads "0.0", so it is "clip", not "hot").
    const zone = db < levels.meterMinDbfs ? null : zoneFor(roundDb(db));
    valueRef.current!.textContent = zone ? formatSignedDb(db) : formatDb(-Infinity);
    displayRef.current!.dataset.zone = zone?.key ?? "";
    zoneRef.current!.textContent = zone?.label ?? "";
  };
  useMeterFrames(
    active,
    () => {
      setMetered(stream.channels(engine.params)); // re-renders only on a change
      show(stream.loudestPeak(engine.params));
    },
    () => show(0),
  );

  const reset = { onClick: () => stream.reset(engine.params), title: "Click to reset peak and clip" };
  return (
    <div className="stream-meter">
      <div className="meter-header">
        <span className="label">{stream.label} (dBFS)</span>
        <div className="peak-db-display" ref={displayRef} {...reset}>
          <span className="peak-label">PEAK</span>
          <span className="peak-zone" ref={zoneRef} />
          <span className="peak-value" ref={valueRef} />
        </div>
      </div>
      <div className="meter-bars" {...reset}>
        {Array.from({ length: channels }, (_, channel) => (
          <ChannelBar key={channel} engine={engine} active={active} stream={stream} channel={channel} />
        ))}
      </div>
    </div>
  );
}

/**
 * Input and output level meters in dBFS (docs/audio-levels.md) over one shared
 * scale: sample peak per channel with peak hold, and clip lights that latch
 * until that stream's bars or peak readout are clicked.
 */
export default function LevelMeters({
  engine,
  active,
  idleInputChannels,
  idleOutputChannels,
}: {
  engine: DemoEngine;
  active: boolean;
  idleInputChannels: number;
  idleOutputChannels: number;
}) {
  const levels = levelsFor(engine.m);
  const marks = [levels.meterMinDbfs, ...INNER_MARKS, levels.meterMaxDbfs];

  return (
    <div className="control-group" style={{ "--zones": zoneGradient(levels) } as CSSProperties}>
      <StreamMeter engine={engine} active={active} stream={INPUT} idleChannels={idleInputChannels} />
      <div className="meter-scale">
        {marks.map((db) => (
          <span key={db} className={`meter-mark${db === 0 ? " unity" : ""}`} style={{ left: `${percentOf(levels, db)}%` }}>
            {db > 0 ? `+${db}` : db}
          </span>
        ))}
      </div>
      <StreamMeter engine={engine} active={active} stream={OUTPUT} idleChannels={idleOutputChannels} />
    </div>
  );
}
