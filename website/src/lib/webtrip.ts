// Runtime loader for the wasm-pack output (pkg/ at the repo root, served at
// /pkg/). The module is deliberately NOT bundled by Vite: the AudioWorklet and
// WebTransport worker re-import the glue by its own `import.meta.url` (see
// crates/web/src/dependent_module.rs) and need its real export names, and
// loading the local build keeps the demo on the current source. Routing the specifier through
// a variable keeps TypeScript and Vite from resolving it at build time; types
// come from the wasm-pack-generated declarations instead.
import type { AudioParams, DeviceInfo, JitterBuffer, WebTripSession } from "../../../pkg/webtrip";

export type WebtripModule = typeof import("../../../pkg/webtrip");
export type { AudioParams, DeviceInfo, JitterBuffer, WebTripSession };

export interface AudioDevices {
  inputDevices: DeviceInfo[];
  outputDevices: DeviceInfo[];
}

// The strings WebTripSession.getState() returns and its state-change callback
// receives (SessionState::as_str in src/lifecycle.rs).
export type SessionState =
  | "idle"
  | "connecting"
  | "connected"
  | "error"
  | "disconnecting";

export interface DemoEngine {
  m: WebtripModule;
  /** The shared controls and meters (never freed; see getDemoEngine). */
  params: AudioParams;
  session: WebTripSession;
}

const WEBTRIP_PKG_URL = "/pkg/webtrip.js";

// One engine per document: the wasm module can only be instantiated once
// against its shared memory, and AudioParams allocations are never freed, so
// remounting the demo route reuses the same session (which supports repeated
// connect/disconnect cycles).
let modulePromise: Promise<WebtripModule> | null = null;
let enginePromise: Promise<DemoEngine> | null = null;

// Instantiation is cached separately from the engine because a default() that
// succeeded must never re-run against the shared memory. Failures here happen
// before instantiation completes (fetching/compiling the module), so clearing
// the cache on rejection is safe to retry; init() only sets the panic hook
// (set_once, idempotent).
function getWebtripModule(): Promise<WebtripModule> {
  modulePromise ??= (async () => {
    try {
      const m = (await import(/* @vite-ignore */ WEBTRIP_PKG_URL)) as WebtripModule;
      await m.default();
      m.init();
      return m;
    } catch (error) {
      modulePromise = null;
      throw error;
    }
  })();
  return modulePromise;
}

export function getDemoEngine(): Promise<DemoEngine> {
  enginePromise ??= (async () => {
    try {
      const m = await getWebtripModule();
      const params = m.createAudioParams();
      return { m, params, session: new m.WebTripSession(params) };
    } catch (error) {
      // Don't cache a rejected promise: a transient failure (e.g. fetching
      // /pkg/webtrip.js) would otherwise poison every future load attempt.
      // Retrying reuses the already-instantiated module when it loaded.
      enginePromise = null;
      throw error;
    }
  })();
  return enginePromise;
}

// The devices the demo can offer. Without AudioContext.setSinkId (Firefox,
// Safari) playback cannot be routed, so no outputs are listed even when the
// browser enumerates some: selecting one would have no effect.
export async function listAudioDevices(m: WebtripModule): Promise<AudioDevices> {
  const devices = (await m.getAudioDevices()) as AudioDevices;
  return "setSinkId" in AudioContext.prototype ? devices : { ...devices, outputDevices: [] };
}

/** Detect iOS / iPadOS (including iPad on iOS 13+ which reports as "Macintosh"). */
export function isIOS(): boolean {
  return (
    /iPad|iPhone|iPod/.test(navigator.userAgent) ||
    (navigator.platform === "MacIntel" && navigator.maxTouchPoints > 1)
  );
}
