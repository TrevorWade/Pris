import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import {
  PrisIpcClient,
  type AudioDeviceDto,
  type RecorderStatsResponse,
} from "./ipc/client";
import type { ClipRecord } from "./ipc/generated/ClipRecord";
import type { DaemonRuntimeInfo } from "./ipc/generated/DaemonRuntimeInfo";
import type { DaemonVersionResponse } from "./ipc/generated/DaemonVersionResponse";
import type { PrisEvent } from "./ipc/generated/PrisEvent";
import type { PrisSettings } from "./ipc/generated/PrisSettings";

interface PendingClipBanner {
  clipId: string;
  endsAtMs: number;
  preRollSec: number;
  postRollSec: number;
}

type StatusBannerKind = "info" | "warn" | "error";

interface StatusBanner {
  id: string;
  kind: StatusBannerKind;
  title: string;
  detail: string;
}

function formatDurationMs(value: number | bigint): string {
  const totalMs = Math.max(0, Number(value));
  const totalSec = totalMs / 1000;
  if (totalSec < 60) {
    return `${totalSec.toFixed(1)}s`;
  }
  const mins = Math.floor(totalSec / 60);
  const secs = Math.floor(totalSec % 60);
  return `${mins}m ${secs.toString().padStart(2, "0")}s`;
}

function formatBytes(value: number | bigint): string {
  const bytes = Math.max(0, Number(value));
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  if (bytes < 1024 * 1024 * 1024) {
    return `${(bytes / (1024 * 1024)).toFixed(2)} MB`;
  }
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}

export function App() {
  const clientRef = useRef(new PrisIpcClient());
  const settingsRef = useRef<PrisSettings | null>(null);
  const [runtime, setRuntime] = useState<DaemonRuntimeInfo | null>(null);
  const [version, setVersion] = useState<DaemonVersionResponse | null>(null);
  const [settings, setSettings] = useState<PrisSettings | null>(null);
  const [stats, setStats] = useState<RecorderStatsResponse | null>(null);
  const [clips, setClips] = useState<ClipRecord[]>([]);
  const [audioDevices, setAudioDevices] = useState<AudioDeviceDto[]>([]);
  const [launchOnStartup, setLaunchOnStartup] = useState<boolean>(false);
  const [preRollSec, setPreRollSec] = useState<number>(30);
  const [postRollSec, setPostRollSec] = useState<number>(0);
  const [gameGainPct, setGameGainPct] = useState<number>(100);
  const [micGainPct, setMicGainPct] = useState<number>(100);
  const [pendingClips, setPendingClips] = useState<PendingClipBanner[]>([]);
  const [banners, setBanners] = useState<StatusBanner[]>([]);
  const [nowMs, setNowMs] = useState<number>(() => Date.now());
  const [error, setError] = useState<string | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);
  const [actionNote, setActionNote] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [actionBusy, setActionBusy] = useState(false);
  const [lastPing, setLastPing] = useState<{
    time: string;
    latencyMs: string;
    count: number;
  } | null>(null);

  const bannerTimersRef = useRef<Map<string, number>>(new Map());

  useEffect(() => {
    settingsRef.current = settings;
  }, [settings]);

  useEffect(() => {
    const timers = bannerTimersRef.current;
    return () => {
      for (const timerId of timers.values()) {
        window.clearTimeout(timerId);
      }
      timers.clear();
    };
  }, []);

  const dismissBanner = useCallback((id: string) => {
    const existing = bannerTimersRef.current.get(id);
    if (existing !== undefined) {
      window.clearTimeout(existing);
      bannerTimersRef.current.delete(id);
    }
    setBanners((prev) => prev.filter((b) => b.id !== id));
  }, []);

  const pushBanner = useCallback(
    (banner: StatusBanner) => {
      setBanners((prev) => {
        const filtered = prev.filter((b) => {
          const same = b.id === banner.id || b.title === banner.title;
          if (same && b.id !== banner.id) {
            const oldTimer = bannerTimersRef.current.get(b.id);
            if (oldTimer !== undefined) {
              window.clearTimeout(oldTimer);
              bannerTimersRef.current.delete(b.id);
            }
          }
          return !same;
        });
        return [banner, ...filtered].slice(0, 5);
      });

      const prevTimer = bannerTimersRef.current.get(banner.id);
      if (prevTimer !== undefined) {
        window.clearTimeout(prevTimer);
        bannerTimersRef.current.delete(banner.id);
      }

      if (banner.kind === "info") {
        const timerId = window.setTimeout(() => {
          bannerTimersRef.current.delete(banner.id);
          setBanners((prev) => prev.filter((b) => b.id !== banner.id));
        }, 5000);
        bannerTimersRef.current.set(banner.id, timerId);
      }
    },
    [],
  );

  const refreshClips = useCallback(async () => {
    try {
      const list = await clientRef.current.listClips(25, 0);
      setClips(list);
    } catch (err) {
      setActionError(
        `Failed to refresh clips: ${err instanceof Error ? err.message : String(err)}`,
      );
    }
  }, []);

  const refreshStats = useCallback(async () => {
    try {
      const next = await clientRef.current.getRecorderStats();
      setStats(next);
    } catch (err) {
      setActionError(
        `Failed to refresh recorder stats: ${err instanceof Error ? err.message : String(err)}`,
      );
    }
  }, []);

  const refreshAudioDevices = useCallback(async () => {
    try {
      const devices = await clientRef.current.listAudioDevices();
      setAudioDevices(devices);
    } catch {
      // Non-fatal: keep previous list if enumeration fails transiently.
    }
  }, []);

  const persistSettings = useCallback(
    async (patch: Partial<PrisSettings>, successNote?: string): Promise<PrisSettings | null> => {
      const current = settingsRef.current;
      if (!current) return null;
      setActionError(null);
      try {
        const updated = await clientRef.current.updateSettings({
          ...current,
          ...patch,
        });
        settingsRef.current = updated;
        setSettings(updated);
        setPreRollSec(updated.clipWindow.preRollSec);
        setPostRollSec(updated.clipWindow.postRollSec);
        setGameGainPct(updated.gameAudioGainPct);
        setMicGainPct(updated.micAudioGainPct);
        if (successNote) {
          setActionNote(successNote);
        }
        return updated;
      } catch (err) {
        setActionError(err instanceof Error ? err.message : String(err));
        return null;
      }
    },
    [],
  );

  const connectAndPing = useCallback(async () => {
    setBusy(true);
    setError(null);
    try {
      const info = await invoke<DaemonRuntimeInfo>("ensure_daemon_running");
      setRuntime(info);
      const started = performance.now();
      await clientRef.current.connect(info);
      const [ver, cfg, recStats, clipList, devices, startupEnabled] = await Promise.all([
        clientRef.current.version(),
        clientRef.current.getSettings(),
        clientRef.current.getRecorderStats(),
        clientRef.current.listClips(25, 0),
        clientRef.current.listAudioDevices().catch(() => [] as AudioDeviceDto[]),
        invoke<boolean>("get_launch_on_startup").catch(() => false),
      ]);
      const elapsed = Math.max(0.1, performance.now() - started);

      // Sync tray preference with Tauri backend right after connecting.
      void invoke("set_minimize_to_tray", { enabled: cfg.minimizeToTray }).catch(() => {});

      setVersion(ver);
      settingsRef.current = cfg;
      setSettings(cfg);
      setPreRollSec(cfg.clipWindow.preRollSec);
      setPostRollSec(cfg.clipWindow.postRollSec);
      setGameGainPct(cfg.gameAudioGainPct);
      setMicGainPct(cfg.micAudioGainPct);
      setStats(recStats);
      setClips(clipList);
      setAudioDevices(devices);
      setLaunchOnStartup(startupEnabled);
      setLastPing((prev) => ({
        time: new Date().toLocaleTimeString(),
        latencyMs: elapsed.toFixed(1),
        count: (prev?.count ?? 0) + 1,
      }));
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setBusy(false);
    }
  }, []);

  useEffect(() => {
    const client = clientRef.current;
    const unsubscribe = client.onEvent((event: PrisEvent) => {
      switch (event.type) {
        case "stateChanged":
          setStats((prev) =>
            prev
              ? {
                  ...prev,
                  state: event.payload.state,
                  activeGame: event.payload.active_game,
                }
              : prev,
          );
          void refreshStats();
          break;
        case "pipelineStats":
          setStats((prev) =>
            prev
              ? {
                  ...prev,
                  captureFps: event.payload.capture_fps,
                  encodeFps: event.payload.encode_fps,
                  droppedFrames: Number(event.payload.dropped_frames),
                }
              : prev,
          );
          break;
        case "clipPending": {
          const remainingMs = Math.max(0, Number(event.payload.remaining_ms));
          if (remainingMs <= 0) {
            break;
          }
          const banner: PendingClipBanner = {
            clipId: event.payload.clip_id,
            endsAtMs: Date.now() + remainingMs,
            preRollSec: Math.round(Number(event.payload.pre_roll_ms) / 1000),
            postRollSec: Math.round(Number(event.payload.post_roll_ms) / 1000),
          };
          setPendingClips((prev) => [
            ...prev.filter((p) => p.clipId !== banner.clipId),
            banner,
          ]);
          setNowMs(Date.now());
          break;
        }
        case "clipSaved":
          setPendingClips((prev) =>
            prev.filter((p) => p.clipId !== event.payload.clip_id),
          );
          setActionNote(
            `Saved "${event.payload.title}" (${formatDurationMs(event.payload.duration_ms)})`,
          );
          void refreshClips();
          break;
        case "targetDetected":
          pushBanner({
            id: `target-detected-${event.payload.pid}`,
            kind: "info",
            title: `Game detected: ${event.payload.name}`,
            detail: `PID ${event.payload.pid} (${event.payload.game_id})`,
          });
          void refreshStats();
          break;
        case "targetBlocked":
          pushBanner({
            id: `target-blocked-${event.payload.pid}`,
            kind: "warn",
            title: `Capture blocked: ${event.payload.name}`,
            detail: `${event.payload.reason} (PID ${event.payload.pid})`,
          });
          break;
        case "diskLow":
          pushBanner({
            id: "disk-low",
            kind: "error",
            title: "Low disk space",
            detail: `Only ${formatBytes(event.payload.available_bytes)} free at ${event.payload.path}`,
          });
          break;
        case "gpuOverload":
          pushBanner({
            id: "gpu-overload",
            kind: "warn",
            title: "Encoder overload detected",
            detail: event.payload.downgraded_preset
              ? `${Number(event.payload.dropped_frames)} dropped frames — switched to ${event.payload.downgraded_preset}`
              : `${Number(event.payload.dropped_frames)} dropped frames while buffering`,
          });
          break;
        default:
          break;
      }
    });

    const unsubscribeDisconnect = client.onDisconnect(() => {
      setRuntime(null);
      setStats(null);
      setPendingClips([]);
      setError("Disconnected from pris-daemon. Click Ping Daemon to reconnect.");
    });

    void connectAndPing();
    return () => {
      unsubscribe();
      unsubscribeDisconnect();
      client.disconnect();
    };
  }, [connectAndPing, pushBanner, refreshClips, refreshStats]);

  // Poll recorder stats every 1s while actively recording.
  useEffect(() => {
    if (!runtime || stats?.state !== "recording") return;
    const timer = window.setInterval(() => {
      void refreshStats();
    }, 1000);
    return () => window.clearInterval(timer);
  }, [runtime, stats?.state, refreshStats]);

  // Tick countdown display smoothly while any post-roll clip is pending.
  useEffect(() => {
    if (pendingClips.length === 0) return;
    const timer = window.setInterval(() => {
      const now = Date.now();
      setNowMs(now);
      setPendingClips((prev) => {
        const next = prev.filter((p) => p.endsAtMs + 15_000 >= now);
        return next.length === prev.length ? prev : next;
      });
    }, 200);
    return () => window.clearInterval(timer);
  }, [pendingClips.length]);

  const outputDevices = useMemo(
    () => audioDevices.filter((d) => !d.isInput),
    [audioDevices],
  );
  const inputDevices = useMemo(
    () => audioDevices.filter((d) => d.isInput),
    [audioDevices],
  );

  const isRecording = stats?.state === "recording";

  const backgroundStatus = useMemo(() => {
    if (!runtime) {
      return { label: "Disconnected", className: "badge" };
    }
    if (isRecording) {
      if (stats?.activeGame) {
        return {
          label: `Buffering: ${stats.activeGame}`,
          className: "badge badge-recording",
        };
      }
      return {
        label: "Manual Replay Buffer",
        className: "badge badge-recording",
      };
    }
    if (settings?.autoRecordGames) {
      return {
        label: "Auto-detecting games (Idle)",
        className: "badge badge-detecting",
      };
    }
    return {
      label: "Manual Replay Buffer (Idle)",
      className: "badge",
    };
  }, [isRecording, runtime, settings?.autoRecordGames, stats?.activeGame]);

  const handleToggleAutoRecord = useCallback(
    async (enabled: boolean) => {
      await persistSettings(
        { autoRecordGames: enabled },
        enabled
          ? "Auto-detect games enabled"
          : "Auto-detect games disabled (manual buffer mode)",
      );
    },
    [persistSettings],
  );

  const handleToggleLaunchOnStartup = useCallback(
    async (enabled: boolean) => {
      setActionError(null);
      try {
        await invoke("set_launch_on_startup", { enabled });
        setLaunchOnStartup(enabled);
        await persistSettings(
          { launchOnStartup: enabled },
          enabled
            ? "Pris will launch quietly in the tray on Windows startup"
            : "Launch on Windows startup disabled",
        );
      } catch (err) {
        setActionError(err instanceof Error ? err.message : String(err));
      }
    },
    [persistSettings],
  );

  const handleToggleMinimizeToTray = useCallback(
    async (enabled: boolean) => {
      setActionError(null);
      try {
        await invoke("set_minimize_to_tray", { enabled });
        await persistSettings(
          { minimizeToTray: enabled },
          enabled
            ? "Closing the window will minimize Pris to the system tray"
            : "Closing the window will quit Pris",
        );
      } catch (err) {
        setActionError(err instanceof Error ? err.message : String(err));
      }
    },
    [persistSettings],
  );

  const handleOutputDeviceChange = useCallback(
    async (deviceId: string) => {
      await persistSettings(
        { audioOutputDeviceId: deviceId || null },
        deviceId ? "Updated output audio device" : "Switched to default output audio device",
      );
    },
    [persistSettings],
  );

  const handleInputDeviceChange = useCallback(
    async (deviceId: string) => {
      await persistSettings(
        { audioInputDeviceId: deviceId || null },
        deviceId ? "Updated microphone device" : "Switched to default microphone",
      );
    },
    [persistSettings],
  );

  const handleToggleGameAudioOnly = useCallback(
    async (enabled: boolean) => {
      await persistSettings(
        { captureGameAudioOnly: enabled },
        enabled
          ? "Per-process game audio capture enabled (when supported)"
          : "Full desktop output audio capture enabled",
      );
    },
    [persistSettings],
  );

  const handleLiveGainChange = useCallback(
    (track: "game" | "mic", nextPct: number) => {
      if (track === "game") {
        setGameGainPct(nextPct);
      } else {
        setMicGainPct(nextPct);
      }
      if (runtime) {
        void clientRef.current.setTrackGain(track, nextPct).catch(() => {});
      }
    },
    [runtime],
  );

  const handleCommitGain = useCallback(
    async (track: "game" | "mic", nextPct: number) => {
      const current = settingsRef.current;
      if (!current) return;
      if (track === "game" && current.gameAudioGainPct === nextPct) return;
      if (track === "mic" && current.micAudioGainPct === nextPct) return;
      await persistSettings(
        track === "game"
          ? { gameAudioGainPct: nextPct }
          : { micAudioGainPct: nextPct },
        track === "game"
          ? `Game / system audio boost saved (${nextPct}%)`
          : `Mic gain saved (${nextPct}%)`,
      );
    },
    [persistSettings],
  );

  const handleStart = useCallback(async () => {
    setActionBusy(true);
    setActionError(null);
    setActionNote(null);
    try {
      const next = await clientRef.current.startRecorder();
      setStats(next);
      setActionNote(`Replay buffer started (${next.encoderBackend})`);
    } catch (err) {
      setActionError(err instanceof Error ? err.message : String(err));
    } finally {
      setActionBusy(false);
    }
  }, []);

  const handleStop = useCallback(async () => {
    setActionBusy(true);
    setActionError(null);
    setActionNote(null);
    try {
      const res = await clientRef.current.stopRecorder();
      setPendingClips([]);
      await Promise.all([refreshStats(), refreshClips()]);
      setActionNote(
        res.flushedClips > 0
          ? `Replay buffer stopped (${res.flushedClips} pending clip(s) flushed)`
          : "Replay buffer stopped",
      );
    } catch (err) {
      setActionError(err instanceof Error ? err.message : String(err));
    } finally {
      setActionBusy(false);
    }
  }, [refreshClips, refreshStats]);

  const handleOpenClipsFolder = useCallback(async () => {
    setActionError(null);
    try {
      await invoke("open_clip_folder", { path: settings?.clipFolder ?? "" });
    } catch (err) {
      setActionError(err instanceof Error ? err.message : String(err));
    }
  }, [settings?.clipFolder]);

  const handleSaveDefaults = useCallback(async () => {
    if (!settings) return;
    setActionBusy(true);
    setActionNote(null);
    const pre = Math.max(0, Math.floor(Number.isFinite(preRollSec) ? preRollSec : 0));
    const post = Math.max(0, Math.floor(Number.isFinite(postRollSec) ? postRollSec : 0));
    await persistSettings(
      {
        clipWindow: {
          ...settings.clipWindow,
          preRollSec: pre,
          postRollSec: post,
        },
      },
      `Saved default clip window (-${pre}s / +${post}s) for Save Clip and ${settings.clipHotkey || "F8"}`,
    );
    setActionBusy(false);
  }, [persistSettings, postRollSec, preRollSec, settings]);

  const handleSaveClip = useCallback(async () => {
    setActionBusy(true);
    setActionError(null);
    setActionNote(null);
    try {
      const pre = Math.max(0, Math.floor(Number.isFinite(preRollSec) ? preRollSec : 0));
      const post = Math.max(0, Math.floor(Number.isFinite(postRollSec) ? postRollSec : 0));
      const res = await clientRef.current.saveClip({
        preRollSec: pre,
        postRollSec: post,
        label: null,
      });
      if (res.status === "saved") {
        setActionNote(`Saved clip ${res.clipId} (-${pre}s / +${post}s)`);
        await refreshClips();
      } else {
        setActionNote(`Queued clip ${res.clipId} — capturing +${post}s post-roll`);
      }
      await refreshStats();
    } catch (err) {
      setActionError(err instanceof Error ? err.message : String(err));
    } finally {
      setActionBusy(false);
    }
  }, [postRollSec, preRollSec, refreshClips, refreshStats]);

  const hotkeyLabel = settings?.clipHotkey || "F8";

  return (
    <main className="shell">
      <header className="topbar">
        <div>
          <h1>Pris</h1>
          <p className="subtitle">Local, anti-cheat-safe Windows game recorder</p>
        </div>
        <button onClick={() => void connectAndPing()} disabled={busy}>
          {busy ? "Checking..." : "Ping Daemon"}
        </button>
      </header>

      {banners.length > 0 && (
        <section className="banner-stack" aria-live="polite">
          {banners.map((banner) => (
            <div key={banner.id} className={`banner banner-${banner.kind}`}>
              <div className="banner-copy">
                <strong>{banner.title}</strong>
                <span>{banner.detail}</span>
              </div>
              <button
                className="banner-dismiss"
                onClick={() => dismissBanner(banner.id)}
                aria-label={`Dismiss ${banner.title}`}
              >
                Dismiss
              </button>
            </div>
          ))}
        </section>
      )}

      <section className="grid">
        <article className="card">
          <h2>Daemon Status</h2>
          {runtime ? (
            <dl>
              <dt>Connection</dt>
              <dd className="ok">Connected ({runtime.wsUrl})</dd>
              <dt>Daemon PID</dt>
              <dd>{runtime.pid}</dd>
              <dt>Version</dt>
              <dd>
                {version
                  ? `${version.version} (IPC v${version.protocolVersion})`
                  : runtime.version}
              </dd>
              <dt>Last Ping</dt>
              <dd>
                {lastPing
                  ? `#${lastPing.count} · ${lastPing.time} (${lastPing.latencyMs} ms)`
                  : "—"}
              </dd>
            </dl>
          ) : (
            <p className="muted">
              Starting or connecting to <code>pris-daemon</code>… Click <strong>Ping Daemon</strong>{" "}
              to retry if needed (build with <code>cargo build -p pris-daemon</code>).
            </p>
          )}
          {error && <p className="error">{error}</p>}
        </article>

        <article className="card">
          <h2>Active Defaults</h2>
          {settings ? (
            <dl>
              <dt>Capture Mode</dt>
              <dd>{settings.captureMode}</dd>
              <dt>Buffer Backend</dt>
              <dd>{settings.bufferBackend}</dd>
              <dt>Clip Window</dt>
              <dd>
                -{settings.clipWindow.preRollSec}s / +{settings.clipWindow.postRollSec}s
              </dd>
              <dt>Clip Hotkey</dt>
              <dd>{hotkeyLabel}</dd>
              <dt>Share Provider</dt>
              <dd>{settings.shareProvider}</dd>
              <dt>Target Encode</dt>
              <dd>
                {settings.videoFps} fps · {settings.videoBitrateKbps} kbps
              </dd>
            </dl>
          ) : (
            <p className="muted">Connect to daemon to inspect persisted settings.</p>
          )}
        </article>

        <article className="card card-wide">
          <div className="card-header">
            <h2>Background &amp; Auto-Capture</h2>
            <span className={backgroundStatus.className}>{backgroundStatus.label}</span>
          </div>

          <div className="toggle-list">
            <label className="toggle-row">
              <input
                type="checkbox"
                checked={settings?.autoRecordGames ?? false}
                disabled={!runtime || !settings}
                onChange={(e) => void handleToggleAutoRecord(e.target.checked)}
              />
              <div>
                <span className="toggle-title">Auto-detect games &amp; buffer in background</span>
                <span className="toggle-hint">
                  Automatically starts the replay buffer when a supported game window is active.
                </span>
              </div>
            </label>

            <label className="toggle-row">
              <input
                type="checkbox"
                checked={launchOnStartup}
                disabled={!runtime || !settings}
                onChange={(e) => void handleToggleLaunchOnStartup(e.target.checked)}
              />
              <div>
                <span className="toggle-title">Launch on Windows startup</span>
                <span className="toggle-hint">
                  Starts Pris quietly minimized to the system tray when you sign in.
                </span>
              </div>
            </label>

            <label className="toggle-row">
              <input
                type="checkbox"
                checked={settings?.minimizeToTray ?? true}
                disabled={!runtime || !settings}
                onChange={(e) => void handleToggleMinimizeToTray(e.target.checked)}
              />
              <div>
                <span className="toggle-title">Minimize to system tray on close</span>
                <span className="toggle-hint">
                  Keeps buffering and hotkey clipping active when you close the main window.
                </span>
              </div>
            </label>
          </div>
        </article>

        <article className="card card-wide">
          <div className="card-header">
            <h2>Audio Routing &amp; Gain</h2>
            <button
              className="btn-secondary"
              onClick={() => void refreshAudioDevices()}
              disabled={!runtime}
            >
              Refresh Devices
            </button>
          </div>

          <div className="audio-grid">
            <label className="field field-select">
              <span>Output Device (Game / System Audio)</span>
              <select
                value={settings?.audioOutputDeviceId ?? ""}
                disabled={!runtime || !settings}
                onChange={(e) => void handleOutputDeviceChange(e.target.value)}
              >
                <option value="">Default Output</option>
                {outputDevices.map((d) => (
                  <option key={d.id} value={d.id}>
                    {d.name}
                    {d.isDefault ? " (Default)" : ""}
                  </option>
                ))}
              </select>
            </label>

            <label className="field field-select">
              <span>Microphone</span>
              <select
                value={settings?.audioInputDeviceId ?? ""}
                disabled={!runtime || !settings}
                onChange={(e) => void handleInputDeviceChange(e.target.value)}
              >
                <option value="">Default Microphone</option>
                {inputDevices.map((d) => (
                  <option key={d.id} value={d.id}>
                    {d.name}
                    {d.isDefault ? " (Default)" : ""}
                  </option>
                ))}
              </select>
            </label>
          </div>

          <label className="toggle-row toggle-row-compact">
            <input
              type="checkbox"
              checked={settings?.captureGameAudioOnly ?? false}
              disabled={!runtime || !settings}
              onChange={(e) => void handleToggleGameAudioOnly(e.target.checked)}
            />
            <div>
              <span className="toggle-title">
                Capture game audio only (per-process when available)
              </span>
              <span className="toggle-hint">
                Isolates the detected game&apos;s audio on supported Windows builds; falls back to
                system output otherwise.
              </span>
            </div>
          </label>

          <div className="gain-grid">
            <label className="slider-field">
              <div className="slider-header">
                <span>Game / System Audio Boost</span>
                <span className="slider-value">{gameGainPct}%</span>
              </div>
              <input
                type="range"
                min={0}
                max={600}
                step={10}
                value={gameGainPct}
                disabled={!runtime || !settings}
                onChange={(e) => handleLiveGainChange("game", Number(e.target.value))}
                onPointerUp={(e) => void handleCommitGain("game", Number(e.currentTarget.value))}
                onKeyUp={(e) => void handleCommitGain("game", Number(e.currentTarget.value))}
                onBlur={(e) => void handleCommitGain("game", Number(e.currentTarget.value))}
              />
              <span className="toggle-hint">
                Boost above 100% helps quiet wireless headsets and low in-game volume levels.
              </span>
            </label>

            <label className="slider-field">
              <div className="slider-header">
                <span>Mic Gain</span>
                <span className="slider-value">{micGainPct}%</span>
              </div>
              <input
                type="range"
                min={0}
                max={300}
                step={5}
                value={micGainPct}
                disabled={!runtime || !settings}
                onChange={(e) => handleLiveGainChange("mic", Number(e.target.value))}
                onPointerUp={(e) => void handleCommitGain("mic", Number(e.currentTarget.value))}
                onKeyUp={(e) => void handleCommitGain("mic", Number(e.currentTarget.value))}
                onBlur={(e) => void handleCommitGain("mic", Number(e.currentTarget.value))}
              />
              <span className="toggle-hint">
                Applied live to your microphone track and persisted for future clips.
              </span>
            </label>
          </div>
        </article>

        <article className="card card-wide">
          <div className="card-header">
            <h2>Replay Buffer Controls</h2>
            <span className={`badge ${isRecording ? "badge-recording" : ""}`}>
              {stats ? stats.state : "disconnected"}
            </span>
          </div>

          <p className="muted">
            Buffers silently in memory/disk — nothing is saved until you click{" "}
            <strong>Save Clip</strong> or press <code>{hotkeyLabel}</code>. You don&apos;t need to
            wait the full pre-roll or stop buffering to save a clip.
          </p>

          <div className="controls-row">
            <button
              className="btn-success"
              onClick={() => void handleStart()}
              disabled={!runtime || actionBusy || isRecording}
            >
              Start Replay Buffer
            </button>
            <button
              className="btn-danger"
              onClick={() => void handleStop()}
              disabled={!runtime || actionBusy || !isRecording}
            >
              Stop Replay Buffer
            </button>

            <label className="field">
              <span>Pre-roll (s)</span>
              <input
                type="number"
                min={0}
                max={300}
                value={preRollSec}
                onChange={(e) => setPreRollSec(Math.max(0, Number(e.target.value) || 0))}
                disabled={!runtime}
              />
            </label>

            <label className="field">
              <span>Post-roll (s)</span>
              <input
                type="number"
                min={0}
                max={120}
                value={postRollSec}
                onChange={(e) => setPostRollSec(Math.max(0, Number(e.target.value) || 0))}
                disabled={!runtime}
              />
            </label>

            <button
              className="btn-secondary"
              onClick={() => void handleSaveDefaults()}
              disabled={!runtime || !settings || actionBusy}
            >
              Save Defaults
            </button>

            <button
              onClick={() => void handleSaveClip()}
              disabled={!runtime || actionBusy || !isRecording}
            >
              Save Clip
            </button>
          </div>

          {pendingClips.length > 0 && (
            <div className="pending-row">
              {pendingClips.map((p) => {
                const remainSec = Math.max(0, (p.endsAtMs - nowMs) / 1000);
                return (
                  <span key={p.clipId} className="badge badge-pending">
                    Pending {p.clipId} (-{p.preRollSec}s / +{p.postRollSec}s):{" "}
                    {remainSec.toFixed(1)}s left
                  </span>
                );
              })}
            </div>
          )}

          {actionNote && <p className="note">{actionNote}</p>}
          {actionError && <p className="error">{actionError}</p>}

          <div className="stats-grid">
            <div>
              <span className="stat-label">State</span>
              <span className="stat-value">{stats?.state ?? "—"}</span>
            </div>
            <div>
              <span className="stat-label">Encoder Backend</span>
              <span className="stat-value">{stats?.encoderBackend ?? "—"}</span>
            </div>
            <div>
              <span className="stat-label">Capture / Encode FPS</span>
              <span className="stat-value">
                {stats
                  ? `${stats.captureFps.toFixed(1)} / ${stats.encodeFps.toFixed(1)}`
                  : "—"}
              </span>
            </div>
            <div>
              <span className="stat-label">Buffered</span>
              <span className="stat-value">
                {stats
                  ? `${(stats.bufferedMs / 1000).toFixed(1)}s / ${(stats.capacityMs / 1000).toFixed(0)}s`
                  : "—"}
              </span>
            </div>
            <div>
              <span className="stat-label">Dropped Frames</span>
              <span className="stat-value">{stats?.droppedFrames ?? "—"}</span>
            </div>
            <div>
              <span className="stat-label">Pending Clips</span>
              <span className="stat-value">{stats?.pendingClips ?? "—"}</span>
            </div>
          </div>
        </article>

        <article className="card card-wide">
          <div className="card-header">
            <h2>Saved Clips</h2>
            <div className="header-actions">
              <button
                className="btn-secondary"
                onClick={() => void handleOpenClipsFolder()}
              >
                Open Folder
              </button>
              <button
                className="btn-secondary"
                onClick={() => void refreshClips()}
                disabled={!runtime}
              >
                Refresh
              </button>
            </div>
          </div>
          {clips.length === 0 ? (
            <p className="muted">
              No saved clips yet. Start the replay buffer and click <strong>Save Clip</strong> (or
              press <code>{hotkeyLabel}</code>).
            </p>
          ) : (
            <ul className="clip-list">
              {clips.map((clip) => (
                <li key={clip.id} className="clip-item">
                  <div className="clip-head">
                    <strong>{clip.title}</strong>
                    <span className="clip-meta">
                      {formatDurationMs(clip.durationMs)} · -
                      {Math.round(Number(clip.preRollMs) / 1000)}s / +
                      {Math.round(Number(clip.postRollMs) / 1000)}s ·{" "}
                      {formatBytes(clip.sizeBytes)}
                    </span>
                  </div>
                  <div className="clip-path">{clip.filePath}</div>
                </li>
              ))}
            </ul>
          )}
        </article>
      </section>
    </main>
  );
}

export default App;
