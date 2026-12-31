import type { AudioDevices, DeviceInfo, JitterBuffer } from "../../lib/webtrip";
import type { Levels } from "./levels";

export type TransportChoice = "auto" | "webrtc" | "webtransport";
export type CaptureMode = "mixToMono" | "stereo" | "mono";
export type JitterMode = JitterBuffer["mode"];

// Server, client name, transport and jitter buffer: restored whenever saved.
export interface ConnectionSettings {
  serverHost: string;
  serverPort: string;
  clientName: string;
  transportChoice: TransportChoice;
  // Each mode keeps its own milliseconds, so switching back restores them.
  jitterMode: JitterMode;
  headroomMs: number;
  toleranceMs: number;
}

// Device selection plus everything tuned for those devices: restored only
// when both saved devices are still present, otherwise all reset to defaults.
export interface DeviceSettings {
  inputDeviceId: string;
  outputDeviceId: string;
  agc: boolean;
  echo: boolean;
  noise: boolean;
  // null until the user picks one: the default depends on the input device.
  captureMode: CaptureMode | null;
  // Linear amplitudes (docs/audio-levels.md): never dB or percent. `inputGain`
  // is the trim's setting; `inputMuted` is the engine mute switch (meters keep
  // reading while muted). Both are persisted independently. `monitorMix` is not
  // an amplitude but a balance, from 0 (all remote) to 1 (all local).
  inputGain: number;
  inputMuted: boolean;
  outputVolume: number;
  monitorMix: number;
}

export type Settings = ConnectionSettings & DeviceSettings;

// Bumped when the level fields changed meaning (dB/percent -> linear): old
// values are indistinguishable from valid linear ones, so they must not load.
const STORAGE_KEY = "webtrip.demo.settings.v2";

const TRANSPORT_CHOICES: readonly TransportChoice[] = ["auto", "webrtc", "webtransport"];
const CAPTURE_MODE_CHOICES: readonly CaptureMode[] = ["mixToMono", "stereo", "mono"];
const JITTER_MODE_CHOICES: readonly JitterMode[] = ["auto", "autoWithHeadroom", "fixed"];

export const MAX_JITTER_MS = 100;

export function jitterBufferFor(mode: JitterMode, headroomMs: number, toleranceMs: number): JitterBuffer {
  if (mode === "autoWithHeadroom") return { mode, headroomMs };
  if (mode === "fixed") return { mode, toleranceMs };
  return { mode };
}

// Keep the current selection if the device is still present, otherwise fall
// back to the first listed device.
export function pickDevice(devices: DeviceInfo[], currentId: string): string {
  return devices.some((d) => d.deviceId === currentId)
    ? currentId
    : (devices[0]?.deviceId ?? "");
}

export function defaultSettings(devices: AudioDevices): Settings {
  return {
    serverHost: window.location.hostname || "localhost",
    serverPort: "4464",
    clientName: "",
    transportChoice: "auto",
    jitterMode: "auto",
    headroomMs: 5,
    toleranceMs: 20,
    inputDeviceId: pickDevice(devices.inputDevices, ""),
    outputDeviceId: pickDevice(devices.outputDevices, ""),
    agc: false,
    echo: false,
    noise: false,
    captureMode: null,
    inputGain: 1,
    inputMuted: false,
    outputVolume: 1,
    monitorMix: 0,
  };
}

// Copies the fields of `raw` whose type matches the corresponding field of
// `fallback` (and, for enums, whose value is allowed); everything else keeps
// the fallback. Guards against hand-edited or stale stored values; levels
// outside what the engine accepts (e.g. from an older format) are dropped.
function sanitize(raw: unknown, fallback: Settings, levels: Levels): Settings {
  const r = (typeof raw === "object" && raw !== null ? raw : {}) as Record<string, unknown>;
  const str = (k: keyof Settings) => (typeof r[k] === "string" ? (r[k] as string) : (fallback[k] as string));
  const bool = (k: keyof Settings) => (typeof r[k] === "boolean" ? (r[k] as boolean) : (fallback[k] as boolean));
  const num = (k: keyof Settings) =>
    typeof r[k] === "number" && Number.isFinite(r[k]) ? (r[k] as number) : (fallback[k] as number);
  const amplitude = (k: keyof Settings, max: number) => {
    const v = num(k);
    return v >= 0 && v <= max ? v : (fallback[k] as number);
  };
  // A trim of 0 would make unmuting silent, so it is not a valid setting. The
  // engine accepts gains below the trim's floor, but the control cannot show
  // them, so a lower saved gain is raised to the floor: what the engine is
  // given then matches what the trim shows.
  const trim = (k: keyof Settings, max: number) => {
    const v = amplitude(k, max);
    return v > 0 ? Math.max(v, levels.toAmplitude(levels.trimMinDb)) : (fallback[k] as number);
  };
  const milliseconds = (k: keyof Settings, min: number) => {
    const v = num(k);
    return v >= min && v <= MAX_JITTER_MS ? v : (fallback[k] as number);
  };
  const oneOf = <T extends string | null>(k: keyof Settings, allowed: readonly T[]) =>
    allowed.includes(r[k] as T) ? (r[k] as T) : (fallback[k] as T);
  return {
    serverHost: str("serverHost"),
    serverPort: str("serverPort"),
    clientName: str("clientName"),
    transportChoice: oneOf("transportChoice", TRANSPORT_CHOICES),
    jitterMode: oneOf("jitterMode", JITTER_MODE_CHOICES),
    headroomMs: milliseconds("headroomMs", 0),
    toleranceMs: milliseconds("toleranceMs", 1),
    inputDeviceId: str("inputDeviceId"),
    outputDeviceId: str("outputDeviceId"),
    agc: bool("agc"),
    echo: bool("echo"),
    noise: bool("noise"),
    captureMode: oneOf("captureMode", CAPTURE_MODE_CHOICES),
    inputGain: trim("inputGain", levels.inputGainMax),
    inputMuted: bool("inputMuted"),
    outputVolume: amplitude("outputVolume", levels.faderMax),
    monitorMix: amplitude("monitorMix", 1),
  };
}

// Browsers without selectable outputs (see listAudioDevices) list none, so the
// only selection that can be saved there is the empty one.
function deviceAvailable(list: DeviceInfo[], id: string): boolean {
  return list.length === 0 ? id === "" : list.some((d) => d.deviceId === id);
}

// Settings for the first render of a visit: saved connection settings always
// apply; the device-dependent group applies only if both saved devices are
// present now, otherwise it is entirely defaults.
export function resolveSettings(saved: unknown, devices: AudioDevices, levels: Levels): Settings {
  const defaults = defaultSettings(devices);
  if (saved == null) return defaults;
  const s = sanitize(saved, defaults, levels);
  const devicesRestored =
    deviceAvailable(devices.inputDevices, s.inputDeviceId) &&
    deviceAvailable(devices.outputDevices, s.outputDeviceId);
  if (devicesRestored) return s;
  return {
    ...defaults,
    serverHost: s.serverHost,
    serverPort: s.serverPort,
    clientName: s.clientName,
    transportChoice: s.transportChoice,
    jitterMode: s.jitterMode,
    headroomMs: s.headroomMs,
    toleranceMs: s.toleranceMs,
  };
}

// Storage can be unavailable or throw (private windows, blocked site data), so
// every access is best-effort: the demo works the same without persistence.
export function loadSavedSettings(): unknown {
  try {
    const text = localStorage.getItem(STORAGE_KEY);
    return text === null ? null : JSON.parse(text);
  } catch {
    return null;
  }
}

export function saveSettings(settings: Settings): void {
  try {
    localStorage.setItem(STORAGE_KEY, JSON.stringify(settings));
  } catch {
    // Persistence is best-effort.
  }
}
