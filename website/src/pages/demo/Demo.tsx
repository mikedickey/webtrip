import { useCallback, useEffect, useRef, useState } from "react";
import {
  getDemoEngine,
  isIOS,
  listAudioDevices,
  type AudioDevices,
  type DemoEngine,
  type SessionState,
} from "../../lib/webtrip";
import LevelMeters from "./LevelMeters";
import { Fader, MonitorMix, Trim } from "./Slider";
import { levelsFor } from "./levels";
import StatsPanel from "./StatsPanel";
import {
  defaultSettings,
  jitterBufferFor,
  loadSavedSettings,
  pickDevice,
  MAX_JITTER_MS,
  resolveSettings,
  saveSettings,
  type CaptureMode,
  type JitterMode,
  type Settings,
  type TransportChoice,
} from "./settings";
import "./demo.css";

type Phase = "loading" | "ready" | "mic-error" | "engine-error";

const SESSION_STATE_LABELS: Record<SessionState, string> = {
  idle: "Not Connected",
  connecting: "Connecting to Server...",
  connected: "Connected",
  error: "Connection Error",
  disconnecting: "Disconnecting...",
};

// The capture button cycles through these in order. Each mode fixes how many
// input device channels are captured and how many are sent; the library's
// send-side channel mapping does the rest (2 captured → 1 sent averages them,
// and 1 captured keeps only the device's first channel).
const CAPTURE_MODES: Record<
  CaptureMode,
  { next: CaptureMode; line1: string; line2: string; inputChannels: number; sendChannels: number }
> = {
  mixToMono: { next: "stereo", line1: "Mix to Mono", line2: "2 → 1 ch", inputChannels: 2, sendChannels: 1 },
  stereo: { next: "mono", line1: "Stereo", line2: "2 ch", inputChannels: 2, sendChannels: 2 },
  mono: { next: "mixToMono", line1: "Mono", line2: "1st ch", inputChannels: 1, sendChannels: 1 },
};

// The probed input count: null when the browser reports none (Safari).
type InputChannels = number | null;

// The capture mode in effect. A 1-channel input is always Mono; otherwise the
// user's choice wins. With no choice, an unreported count defaults to Mono:
// the second channel may be silent padding, which mixing would average in.
function effectiveCaptureMode(channels: InputChannels, choice: CaptureMode | null): CaptureMode {
  if (channels === 1) return "mono";
  return choice ?? (channels === null ? "mono" : "mixToMono");
}

// The demo always asks the peer for stereo; the library maps whatever the
// peer actually sends onto the output device.
const RECEIVE_CHANNELS = 2;

// Playback is stereo unless the output device has only one channel.
const outputChannelsFor = (deviceChannels: number) => (deviceChannels >= 2 ? 2 : 1);

// Everything that is fixed when audio starts, so changing any of it while
// connected restarts audio.
type AudioSettings = Pick<
  Settings,
  "inputDeviceId" | "outputDeviceId" | "agc" | "echo" | "noise" | "captureMode"
>;

const sameAudioSettings = (a: AudioSettings, b: AudioSettings) =>
  a.inputDeviceId === b.inputDeviceId &&
  a.outputDeviceId === b.outputDeviceId &&
  a.agc === b.agc &&
  a.echo === b.echo &&
  a.noise === b.noise &&
  a.captureMode === b.captureMode;

// Disconnect and release the mic. An audio restart takes the audio out of
// connect()'s hands, so disconnect() alone would leave it running.
async function hangUp(session: DemoEngine["session"]) {
  await Promise.all([session.disconnect(), session.stopAudio()]);
}

// Our own disconnect cancelling a connect or audio start in progress.
const isAbort = (error: unknown) => error instanceof Error && error.name === "AbortError";

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

// The channel count of a selected device, probed whenever the id or probe
// nonce changes. undefined means "not yet known" (this device's probe is still
// to run or in flight), null that the browser reports no count. A failed probe
// assumes 2: capture and playback clamp to what the device really grants, so
// this never over-requests.
//
// Nothing is probed on its own while `locked`: the input probe's getUserMedia
// on a device that is already capturing may disturb the live track. An audio
// restart calls the returned `probeNow` instead, once it has stopped capture;
// otherwise the probe runs on unlock. A device already probed at this nonce is
// not probed again.
function useDeviceChannels<T extends number | undefined>(
  probe: ((deviceId?: string) => Promise<T>) | undefined,
  deviceId: string,
  probeNonce: number,
  locked: boolean,
  kind: "input" | "output",
): [channels: number | null | undefined, probeNow: (deviceId: string) => Promise<number | null>] {
  // Kept with the device it describes: while locked, the selection can change
  // well before the new device is probed.
  const [probed, setProbed] = useState<{ deviceId: string; count: number | null } | null>(null);
  const latest = useRef<{ key: string; count: Promise<number | null> } | null>(null);
  const probeNow = useCallback(
    (id: string) => {
      const key = `${id}\n${probeNonce}`;
      if (latest.current?.key === key) return latest.current.count;
      setProbed(null);
      const count = (probe ? probe(id || undefined) : Promise.resolve(2))
        .catch((error: unknown) => {
          console.warn(`Failed to probe ${kind} device channels:`, error);
          return 2;
        })
        .then((n) => n ?? null);
      latest.current = { key, count };
      void count.then((n) => {
        if (latest.current?.key === key) setProbed({ deviceId: id, count: n });
      });
      return count;
    },
    [probe, probeNonce, kind],
  );
  useEffect(() => {
    if (probe && !locked) void probeNow(deviceId);
  }, [probe, probeNow, deviceId, locked]);
  return [probed?.deviceId === deviceId ? probed.count : undefined, probeNow];
}

function ToggleButton({
  active,
  line1,
  line2,
  onClick,
  disabled = false,
}: {
  active: boolean;
  line1: string;
  line2: string;
  onClick: () => void;
  disabled?: boolean;
}) {
  return (
    <button
      className={`toggle-btn-compact${active ? " active" : ""}`}
      onClick={onClick}
      disabled={disabled}
    >
      <span className="toggle-line1">{line1}</span>
      <span className="toggle-line2">{line2}</span>
    </button>
  );
}

export default function Demo() {
  const [phase, setPhase] = useState<Phase>("loading");
  const [engine, setEngine] = useState<DemoEngine | null>(null);
  const [devices, setDevices] = useState<AudioDevices | null>(null);
  const [sessionState, setSessionState] = useState<SessionState>("idle");
  const [busy, setBusy] = useState(false);
  const [connectError, setConnectError] = useState<string | null>(null);

  const [serverHost, setServerHost] = useState(window.location.hostname || "localhost");
  const [serverPort, setServerPort] = useState("4464");
  const [clientName, setClientName] = useState("");
  const [transportChoice, setTransportChoice] = useState<TransportChoice>("auto");
  const [jitterMode, setJitterMode] = useState<JitterMode>("auto");
  const [headroomMs, setHeadroomMs] = useState(5);
  const [toleranceMs, setToleranceMs] = useState(20);
  const [activeTransport, setActiveTransport] = useState<"webrtc" | "webtransport">("webrtc");
  const [inputDeviceId, setInputDeviceId] = useState("");
  const [outputDeviceId, setOutputDeviceId] = useState("");

  // Bumped on `devicechange` so the probes re-run even when the selected ids
  // are unchanged: "default" may now point at different hardware.
  const [probeNonce, setProbeNonce] = useState(0);

  const [agc, setAgc] = useState(false);
  const [echo, setEcho] = useState(false);
  const [noise, setNoise] = useState(false);
  // The user's choice for multi-channel inputs, null until they make one. A
  // 1-channel input always captures Mono without overwriting this, so
  // switching back to a multi-channel device restores the choice.
  const [captureMode, setCaptureMode] = useState<CaptureMode | null>(null);

  // Linear amplitudes, as the engine and the saved settings carry them.
  // Trim and mute are independent engine params: mute zeroes the send path
  // after metering, so the input meters keep reading while muted.
  const [trimGain, setTrimGain] = useState(1);
  const [inputMuted, setInputMuted] = useState(false);
  const [outputVolume, setOutputVolume] = useState(1);
  const [monitorMix, setMonitorMix] = useState(0);

  const [showIosPrompt, setShowIosPrompt] = useState(false);

  const engineRef = useRef<DemoEngine | null>(null);
  // Synchronous re-entry guard for handleConnect: `busy` disables the button
  // only after a re-render, so two clicks dispatched in one task would both
  // run it. The session dials once either way, but the second call's
  // "already in progress" rejection would show as an error on a live connect.
  const connectingRef = useRef(false);
  const mountedRef = useRef(false);
  // The audio settings last applied to the session, whether or not audio then
  // started: a failed start is retried only once a setting changes.
  const appliedAudioRef = useRef<AudioSettings | null>(null);
  const wantedAudioRef = useRef<AudioSettings | null>(null);
  const syncingAudioRef = useRef(false);
  // False while audio is stopped under a live connection, when the meters
  // would otherwise freeze at their last reading.
  const [audioRunning, setAudioRunning] = useState(false);

  // Puts every persisted setting into the UI and pushes the levels to the
  // engine, whose shared params otherwise keep whatever a previous mount set.
  const applySettings = (eng: DemoEngine, s: Settings) => {
    setServerHost(s.serverHost);
    setServerPort(s.serverPort);
    setClientName(s.clientName);
    setTransportChoice(s.transportChoice);
    setJitterMode(s.jitterMode);
    setHeadroomMs(s.headroomMs);
    setToleranceMs(s.toleranceMs);
    setInputDeviceId(s.inputDeviceId);
    setOutputDeviceId(s.outputDeviceId);
    setAgc(s.agc);
    setEcho(s.echo);
    setNoise(s.noise);
    setCaptureMode(s.captureMode);
    setTrimGain(s.inputGain);
    setInputMuted(s.inputMuted);
    setOutputVolume(s.outputVolume);
    setMonitorMix(s.monitorMix);
    eng.params.setInputGain(s.inputGain);
    eng.params.setInputMuted(s.inputMuted);
    eng.params.setOutputVolume(s.outputVolume);
    eng.params.setMonitorMix(s.monitorMix);
  };

  // Persist on every change, but only once the saved settings have been
  // applied: before that the state is still the pre-load defaults.
  useEffect(() => {
    if (phase !== "ready") return;
    saveSettings({
      serverHost, serverPort, clientName, transportChoice,
      jitterMode, headroomMs, toleranceMs,
      inputDeviceId, outputDeviceId, agc, echo, noise, captureMode,
      inputGain: trimGain, inputMuted, outputVolume, monitorMix,
    });
  }, [
    phase, serverHost, serverPort, clientName, transportChoice,
    jitterMode, headroomMs, toleranceMs,
    inputDeviceId, outputDeviceId, agc, echo, noise, captureMode,
    trimGain, inputMuted, outputVolume, monitorMix,
  ]);

  // Unlike the other connection settings, this one can change at any time.
  useEffect(() => {
    engine?.session.setJitterBuffer(jitterBufferFor(jitterMode, headroomMs, toleranceMs));
  }, [engine, jitterMode, headroomMs, toleranceMs]);

  // Bumped by the retry button on the engine-error screen; getDemoEngine()
  // clears its cache on failure, so re-running the effect starts a fresh load.
  const [loadAttempt, setLoadAttempt] = useState(0);

  useEffect(() => {
    let cancelled = false;
    mountedRef.current = true;
    (async () => {
      let eng: DemoEngine;
      try {
        eng = await getDemoEngine();
      } catch (error) {
        console.error("Failed to load WebTrip engine:", error);
        if (!cancelled) setPhase("engine-error");
        return;
      }
      if (cancelled) return;
      // Expose the engine to the unmount cleanup before any further awaits.
      engineRef.current = eng;
      eng.session.setOnStateChange((state: string) => setSessionState(state as SessionState));
      // The singleton session outlives this component and may still be
      // connected (or tearing down) from a previous mount; sync the UI to it,
      // including which transport it is using.
      setSessionState(eng.session.getState() as SessionState);
      setActiveTransport(
        eng.session.getTransportType() === eng.m.TransportType.WebTransport ? "webtransport" : "webrtc",
      );
      try {
        const devs = await listAudioDevices(eng.m);
        if (cancelled) return;
        setEngine(eng);
        setDevices(devs);
        applySettings(eng, resolveSettings(loadSavedSettings(), devs, levelsFor(eng.m)));
        setPhase("ready");
      } catch (error) {
        console.error(error);
        if (!cancelled) setPhase("mic-error");
      }
    })().catch(console.error);
    return () => {
      cancelled = true;
      mountedRef.current = false;
      if (engineRef.current) void hangUp(engineRef.current.session);
    };
  }, [loadAttempt]);

  // Re-list devices when hardware is plugged in or removed, falling back to
  // the first device if a selected one disappeared, and re-probe channels.
  useEffect(() => {
    if (!engine) return;
    const mediaDevices = navigator.mediaDevices;
    let cancelled = false;
    const handleDeviceChange = async () => {
      try {
        const devs = await listAudioDevices(engine.m);
        if (cancelled) return;
        setDevices(devs);
        setInputDeviceId((current) => pickDevice(devs.inputDevices, current));
        setOutputDeviceId((current) => pickDevice(devs.outputDevices, current));
        setProbeNonce((nonce) => nonce + 1);
      } catch (error) {
        console.error("Failed to refresh audio devices:", error);
      }
    };
    mediaDevices?.addEventListener("devicechange", handleDeviceChange);
    return () => {
      cancelled = true;
      mediaDevices?.removeEventListener("devicechange", handleDeviceChange);
    };
  }, [engine]);

  const connected = sessionState === "connected";
  const connecting = sessionState === "connecting";
  // Connection settings are applied at connect time, while the session is
  // idle, so they are locked from the moment a connect starts until the
  // session is back to idle.
  const configLocked = busy || sessionState !== "idle";
  // Audio settings can also change while connected: see syncAudio.
  const audioLocked = busy || (sessionState !== "idle" && !connected);

  const [inputDeviceChannels, probeInput] = useDeviceChannels(
    engine?.m.getInputDeviceChannels,
    inputDeviceId,
    probeNonce,
    configLocked,
    "input",
  );
  const [outputDeviceChannels, probeOutput] = useDeviceChannels(
    engine?.m.getOutputDeviceChannels,
    outputDeviceId,
    probeNonce,
    configLocked,
    "output",
  );

  const webTransportAvailable = engine?.m.WebTripSession.isWebTransportAvailable() ?? false;

  // Keep the session's transport in sync with the selector ("auto" resolves
  // to WebTransport when available, else WebRTC). Applied only while idle:
  // setTransportType is ignored in any other state, and the label must keep
  // reflecting the transport the session is actually connecting with or using.
  useEffect(() => {
    if (!engine || sessionState !== "idle") return;
    const resolved =
      transportChoice === "auto"
        ? webTransportAvailable
          ? "webtransport"
          : "webrtc"
        : transportChoice;
    engine.session.setTransportType(
      resolved === "webtransport" ? engine.m.TransportType.WebTransport : engine.m.TransportType.WebRTC,
    );
    setActiveTransport(resolved);
  }, [engine, transportChoice, webTransportAvailable, sessionState]);

  // An error state means an established connection dropped: report it and
  // tear the session down so it returns to a reconnectable idle state.
  useEffect(() => {
    const session = engineRef.current?.session;
    if (sessionState !== "error" || !session) return;
    setConnectError("Connection lost.");
    void hangUp(session);
  }, [sessionState]);

  // On iOS Safari, AudioContext.resume() requires a user gesture and may not
  // have resolved yet. If the context is still suspended, show a one-time tap
  // banner so the user can unlock audio output without having to reconnect.
  const promptIfSuspended = (session: DemoEngine["session"]) => {
    if (isIOS() && session.isAudioSuspended()) setShowIosPrompt(true);
  };

  // Connect with `audio`, reporting any failure in the UI.
  const dial = async (
    { session }: DemoEngine,
    audio: AudioSettings,
    inputChannels: InputChannels,
    outputChannels: number,
  ) => {
    const mode = CAPTURE_MODES[effectiveCaptureMode(inputChannels, audio.captureMode)];
    connectingRef.current = true;
    setConnectError(null);
    setBusy(true);
    try {
      // The device counts can only be set once audio has stopped, and a
      // disconnect may still be stopping it.
      await session.stopAudio();
      // Apply the channel configuration now, while the session is idle.
      // Applying it at connect time also means a remount never has to re-sync
      // the singleton session.
      session.setReceiveChannels(RECEIVE_CHANNELS);
      session.setOutputChannels(outputChannelsFor(outputChannels));
      session.setInputChannels(mode.inputChannels);
      session.setSendChannels(mode.sendChannels);
      // Store the sink before connecting so start_capture routes playback to
      // it during engine bring-up, instead of starting on the default output.
      await session.setOutputDevice(audio.outputDeviceId || undefined);
      if (!mountedRef.current) return;
      appliedAudioRef.current = audio;
      await session.connect(
        serverHost.trim(),
        parseInt(serverPort, 10) || 4464,
        audio.inputDeviceId || undefined,
        audio.agc,
        audio.echo,
        audio.noise,
        clientName.trim() || undefined,
      );
      setAudioRunning(true);
      promptIfSuspended(session);
    } catch (error) {
      if (isAbort(error)) return;
      console.error("Failed to connect:", error);
      setConnectError(`Connection failed: ${errorMessage(error)}`);
    } finally {
      connectingRef.current = false;
      setBusy(false);
    }
  };

  const handleConnect = () => {
    const audio = wantedAudioRef.current;
    if (!engine || !audio || inputDeviceChannels === undefined || outputDeviceChannels == null) {
      return;
    }
    if (!serverHost.trim()) {
      setConnectError("Please enter a server host.");
      return;
    }
    if (connectingRef.current) return;
    void dial(engine, audio, inputDeviceChannels, outputDeviceChannels);
  };

  const handleDisconnect = () => {
    if (engine) void hangUp(engine.session);
  };

  // Bring a live connection's audio in line with the selected settings. Only
  // audio restarts, unless the number of channels sent changes (switching to
  // or from Stereo): that is fixed for a connection, so it takes a reconnect.
  // Settings changed while this runs are picked up by its next pass.
  const syncAudio = async (engine: DemoEngine) => {
    const { session } = engine;
    // Read afresh after every await: the connection may have ended meanwhile.
    const isConnected = () => session.getState() === "connected";
    if (syncingAudioRef.current) return;
    syncingAudioRef.current = true;
    try {
      for (;;) {
        const wanted = wantedAudioRef.current;
        const applied = appliedAudioRef.current;
        // Nothing applied: a previous mount's connection, on its way down.
        if (!wanted || !applied || !isConnected() || sameAudioSettings(wanted, applied)) return;
        appliedAudioRef.current = wanted;
        setConnectError(null);
        setAudioRunning(false);
        try {
          await session.stopAudio();
          const inputChannels = await probeInput(wanted.inputDeviceId);
          const outputChannels = (await probeOutput(wanted.outputDeviceId)) ?? 2;
          if (!isConnected()) return;
          if (!sameAudioSettings(wantedAudioRef.current ?? wanted, wanted)) continue;

          const mode = CAPTURE_MODES[effectiveCaptureMode(inputChannels, wanted.captureMode)];
          if (mode.sendChannels !== session.getSendChannels()) {
            setBusy(true);
            await hangUp(session);
            if (!mountedRef.current) return;
            await dial(engine, wanted, inputChannels, outputChannels);
            continue;
          }

          session.setOutputChannels(outputChannelsFor(outputChannels));
          session.setInputChannels(mode.inputChannels);
          await session.setOutputDevice(wanted.outputDeviceId || undefined);
          if (!isConnected()) return;
          await session.startAudio(wanted.inputDeviceId || undefined, wanted.agc, wanted.echo, wanted.noise);
          setAudioRunning(true);
          promptIfSuspended(session);
        } catch (error) {
          if (isAbort(error)) return;
          console.error("Failed to restart audio:", error);
          setConnectError(`Could not restart audio: ${errorMessage(error)}`);
        }
      }
    } finally {
      syncingAudioRef.current = false;
    }
  };

  useEffect(() => {
    wantedAudioRef.current = { inputDeviceId, outputDeviceId, agc, echo, noise, captureMode };
    if (engine && connected) void syncAudio(engine);
    // syncAudio is left out: it is a new function every render, and what it
    // closes over (the connection settings) is locked while connected.
  }, [engine, connected, inputDeviceId, outputDeviceId, agc, echo, noise, captureMode]);

  // While connected, the connection settings keep describing the live
  // connection (and a reconnect for Stereo dials them), so only the rest reset.
  const handleRestoreDefaults = () => {
    if (!engine || !devices) return;
    const defaults = defaultSettings(devices);
    applySettings(
      engine,
      configLocked ? { ...defaults, serverHost, serverPort, clientName, transportChoice } : defaults,
    );
  };

  const handleIosResume = async () => {
    try {
      await engine?.session.resumeAudio();
    } catch {
      // Best-effort; audio may still work via implicit unlock.
    } finally {
      setShowIosPrompt(false);
    }
  };

  if (phase === "loading") {
    return (
      <div className="demo-page">
        <div className="card loading">
          <div className="loading-spinner" />
          <div className="loading-text">Initializing audio...</div>
        </div>
      </div>
    );
  }

  if (phase === "engine-error") {
    return (
      <div className="demo-page">
        <div className="card error">
          <h2>Failed to Load Audio Engine</h2>
          <p>Check your network connection and try again.</p>
          <button
            className="action-btn primary"
            onClick={() => {
              setPhase("loading");
              setLoadAttempt((attempt) => attempt + 1);
            }}
          >
            Retry
          </button>
        </div>
      </div>
    );
  }

  if (phase === "mic-error" || !engine || !devices) {
    return (
      <div className="demo-page">
        <div className="card error">
          <h2>Microphone Access Required</h2>
          <p>Please allow microphone access and refresh the page.</p>
        </div>
      </div>
    );
  }

  const levels = levelsFor(engine.m);
  const shownCaptureMode = effectiveCaptureMode(inputDeviceChannels ?? null, captureMode);
  const deviceChannelsKnown = inputDeviceChannels !== undefined && outputDeviceChannels !== undefined;
  const statusLabel = connected
    ? `Connected (${activeTransport === "webtransport" ? "WebTransport" : "WebRTC"})`
    : SESSION_STATE_LABELS[sessionState] ?? sessionState;

  return (
    <div className="demo-page">
      <div className="card">
        {showIosPrompt && (
          <div
            className="ios-audio-prompt"
            role="button"
            tabIndex={0}
            onClick={handleIosResume}
            onKeyDown={(e) => {
              if (e.key === "Enter" || e.key === " ") handleIosResume();
            }}
          >
            Tap here to enable audio output
          </div>
        )}

        <h1 className="title">WebTrip Demo</h1>
        <p className="subtitle">Real-time lossless audio streaming using WebAssembly</p>

        <div className="section-header">Studio Connection</div>
        <div className={`connection-status ${sessionState}`}>
          <span className="status-dot" />
          <span className="status-text">{statusLabel}</span>
        </div>

        {connected && <StatsPanel engine={engine} />}

        <div className="host-port-row">
          <div className="control-group host-group">
            <label className="label" htmlFor="server-host">Server Host</label>
            <input
              id="server-host"
              type="text"
              className="text-input"
              placeholder="studio.jacktrip.org"
              value={serverHost}
              disabled={configLocked}
              onChange={(e) => setServerHost(e.target.value)}
            />
          </div>
          <div className="control-group port-group">
            <label className="label" htmlFor="server-port">Port</label>
            <input
              id="server-port"
              type="number"
              className="text-input"
              placeholder="4464"
              value={serverPort}
              disabled={configLocked}
              onChange={(e) => setServerPort(e.target.value)}
            />
          </div>
        </div>

        <div className="control-group">
          <label className="label" htmlFor="client-name">Client Name (Optional)</label>
          <input
            id="client-name"
            type="text"
            className="text-input"
            placeholder="Leave empty for anonymous"
            value={clientName}
            disabled={configLocked}
            onChange={(e) => setClientName(e.target.value)}
          />
        </div>

        <div className="control-group">
          <label className="label" htmlFor="transport">Transport</label>
          <select
            id="transport"
            className="select"
            value={transportChoice}
            disabled={configLocked}
            onChange={(e) => setTransportChoice(e.target.value as TransportChoice)}
          >
            <option value="auto">Auto</option>
            <option value="webrtc">WebRTC</option>
            <option value="webtransport" disabled={!webTransportAvailable}>
              WebTransport{webTransportAvailable ? "" : " (Not Available)"}
            </option>
          </select>
        </div>

        <div className="control-group">
          <label className="label" htmlFor="jitter-buffer">Jitter Buffer</label>
          <select
            id="jitter-buffer"
            className="select"
            value={jitterMode}
            onChange={(e) => setJitterMode(e.target.value as JitterMode)}
          >
            <option value="auto">Auto</option>
            <option value="autoWithHeadroom">Auto with fixed headroom</option>
            <option value="fixed">Fixed</option>
          </select>
        </div>
        {jitterMode !== "auto" && (
          <div className="control-group">
            <label className="label" htmlFor="jitter-ms">
              {jitterMode === "fixed" ? `Tolerance: ${toleranceMs} ms` : `Headroom: ${headroomMs} ms`}
            </label>
            <input
              id="jitter-ms"
              type="range"
              className="range-input"
              min={jitterMode === "fixed" ? 1 : 0}
              max={MAX_JITTER_MS}
              value={jitterMode === "fixed" ? toleranceMs : headroomMs}
              onChange={(e) =>
                (jitterMode === "fixed" ? setToleranceMs : setHeadroomMs)(Number(e.target.value))
              }
            />
          </div>
        )}

        <div className="connection-buttons">
          <button
            className="action-btn primary"
            disabled={configLocked || !deviceChannelsKnown}
            onClick={handleConnect}
          >
            {connected ? "Connected" : busy || connecting ? "Connecting..." : "Connect to Studio"}
          </button>
          <button
            className="action-btn secondary"
            disabled={!connected && !connecting}
            onClick={handleDisconnect}
          >
            Disconnect
          </button>
        </div>
        {connectError && (
          <p className="connect-error" role="alert">
            {connectError}
          </p>
        )}

        <div className="section-header">Audio Devices</div>
        <div className="control-group">
          <label className="label" htmlFor="input-device">Input Device</label>
          <select
            id="input-device"
            className="select"
            value={inputDeviceId}
            disabled={audioLocked}
            onChange={(e) => setInputDeviceId(e.target.value)}
          >
            {devices.inputDevices.map((d) => (
              <option key={d.deviceId} value={d.deviceId}>
                {d.label || `Device ${d.deviceId.substring(0, 8)}`}
              </option>
            ))}
          </select>
        </div>
        <div className="control-group">
          <label className="label" htmlFor="output-device">Output Device</label>
          {devices.outputDevices.length > 0 ? (
            <select
              id="output-device"
              className="select"
              value={outputDeviceId}
              disabled={audioLocked}
              onChange={(e) => setOutputDeviceId(e.target.value)}
            >
              {devices.outputDevices.map((d) => (
                <option key={d.deviceId} value={d.deviceId}>
                  {d.label || `Device ${d.deviceId.substring(0, 8)}`}
                </option>
              ))}
            </select>
          ) : (
            <>
              {/* No selectable outputs (see listAudioDevices, and browsers
                  that enumerate none): show a disabled placeholder. */}
              <select
                id="output-device"
                className="select"
                disabled
                title="Output device selection is not supported on this browser"
              >
                <option>System Default</option>
              </select>
              <p className="device-note">Output routing is not available on this browser.</p>
            </>
          )}
        </div>

        <div className="section-header">Audio Processing</div>
        <div className="toggles-grid">
          <ToggleButton
            active={agc}
            line1="AGC"
            line2="Auto Gain"
            onClick={() => setAgc(!agc)}
            disabled={audioLocked}
          />
          <ToggleButton
            active={echo}
            line1="Echo"
            line2="Cancellation"
            onClick={() => setEcho(!echo)}
            disabled={audioLocked}
          />
          <ToggleButton
            active={noise}
            line1="Noise"
            line2="Suppression"
            onClick={() => setNoise(!noise)}
            disabled={audioLocked}
          />
          {inputDeviceChannels === 1 ? (
            <ToggleButton active={false} line1="Mono" line2="1 ch" onClick={() => {}} disabled />
          ) : (
            inputDeviceChannels !== undefined && (
              <ToggleButton
                active={shownCaptureMode === "stereo"}
                line1={CAPTURE_MODES[shownCaptureMode].line1}
                line2={CAPTURE_MODES[shownCaptureMode].line2}
                onClick={() => setCaptureMode(CAPTURE_MODES[shownCaptureMode].next)}
                disabled={audioLocked}
              />
            )
          )}
        </div>

        <div className="section-header">Gain Controls</div>
        <div className="sliders-container">
          <Trim
            label="Input Gain"
            levels={levels}
            value={trimGain}
            defaultValue={1}
            muted={inputMuted}
            onChange={(v) => {
              setTrimGain(v);
              engine.params.setInputGain(v);
            }}
            onToggleMute={() => {
              const next = !inputMuted;
              setInputMuted(next);
              engine.params.setInputMuted(next);
            }}
          />
          <Fader
            label="Output Volume"
            levels={levels}
            value={outputVolume}
            defaultValue={1}
            onChange={(v) => {
              setOutputVolume(v);
              engine.params.setOutputVolume(v);
            }}
          />
          <MonitorMix
            value={monitorMix}
            onChange={(mix) => {
              setMonitorMix(mix);
              engine.params.setMonitorMix(mix);
            }}
          />
        </div>

        <LevelMeters
          engine={engine}
          active={connected && audioRunning}
          idleInputChannels={CAPTURE_MODES[shownCaptureMode].sendChannels}
          idleOutputChannels={outputChannelsFor(outputDeviceChannels ?? 2)}
        />

        <button
          className="action-btn secondary reset-btn"
          disabled={audioLocked}
          onClick={handleRestoreDefaults}
        >
          Restore Defaults
        </button>
      </div>
    </div>
  );
}
