import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { ClipEditor } from "./components/ClipEditor";
import { ClipHub } from "./components/ClipHub";
import { SettingsView } from "./components/SettingsView";
import {
  PrisIpcClient,
  type AudioDeviceDto,
  type RecorderStatsResponse,
} from "./ipc/client";
import type { ClipRecord } from "./ipc/generated/ClipRecord";
import type { DaemonRuntimeInfo } from "./ipc/generated/DaemonRuntimeInfo";
import type { DaemonVersionResponse } from "./ipc/generated/DaemonVersionResponse";
import type { GameSummary } from "./ipc/generated/GameSummary";
import type { PrisEvent } from "./ipc/generated/PrisEvent";
import type { PrisSettings } from "./ipc/generated/PrisSettings";

type ActiveTab = "hub" | "editor" | "settings";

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
  const bannerTimersRef = useRef<Map<string, number>>(new Map());
  const toastSeqRef = useRef(1);

  const [activeTab, setActiveTab] = useState<ActiveTab>("hub");
  const [selectedClip, setSelectedClip] = useState<ClipRecord | null>(null);

  const [runtime, setRuntime] = useState<DaemonRuntimeInfo | null>(null);
  const [version, setVersion] = useState<DaemonVersionResponse | null>(null);
  const [settings, setSettings] = useState<PrisSettings | null>(null);
  const [stats, setStats] = useState<RecorderStatsResponse | null>(null);
  const [games, setGames] = useState<GameSummary[]>([]);
  const [audioDevices, setAudioDevices] = useState<AudioDeviceDto[]>([]);
  const [launchOnStartup, setLaunchOnStartup] = useState<boolean>(false);
  const [refreshToken, setRefreshToken] = useState(0);

  const [pendingClips, setPendingClips] = useState<PendingClipBanner[]>([]);
  const [banners, setBanners] = useState<StatusBanner[]>([]);
  const [nowMs, setNowMs] = useState<number>(() => Date.now());
  const [busy, setBusy] = useState(false);
  const [actionBusy, setActionBusy] = useState(false);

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

  const pushBanner = useCallback((banner: StatusBanner) => {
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
  }, []);

  const notify = useCallback(
    (message: string, isError = false) => {
      pushBanner({
        id: `toast-${toastSeqRef.current++}`,
        kind: isError ? "error" : "info",
        title: isError ? "Action failed" : "Pris",
        detail: message,
      });
    },
    [pushBanner],
  );

  const refreshGames = useCallback(async () => {
    try {
      const list = await clientRef.current.listGames();
      setGames(list);
    } catch {
      // Non-fatal: keep previous game list if transient error occurs.
    }
  }, []);

  const refreshStats = useCallback(async () => {
    try {
      const next = await clientRef.current.getRecorderStats();
      setStats(next);
    } catch {
      // Ignore transient polling failures.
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
    async (
      patch: Partial<PrisSettings>,
      successNote?: string,
    ): Promise<PrisSettings | null> => {
      const current = settingsRef.current;
      if (!current) return null;
      try {
        const updated = await clientRef.current.updateSettings({
          ...current,
          ...patch,
        });
        settingsRef.current = updated;
        setSettings(updated);
        if (successNote) {
          notify(successNote, false);
        }
        return updated;
      } catch (err) {
        notify(err instanceof Error ? err.message : String(err), true);
        return null;
      }
    },
    [notify],
  );

  const connectAndPing = useCallback(async () => {
    setBusy(true);
    try {
      const info = await invoke<DaemonRuntimeInfo>("ensure_daemon_running");
      setRuntime(info);
      const started = performance.now();
      await clientRef.current.connect(info);
      const [ver, cfg, recStats, gameList, devices, startupEnabled] =
        await Promise.all([
          clientRef.current.version(),
          clientRef.current.getSettings(),
          clientRef.current.getRecorderStats(),
          clientRef.current.listGames().catch(() => [] as GameSummary[]),
          clientRef.current.listAudioDevices().catch(() => [] as AudioDeviceDto[]),
          invoke<boolean>("get_launch_on_startup").catch(() => false),
        ]);
      const elapsed = Math.max(0.1, performance.now() - started);

      void invoke("set_minimize_to_tray", { enabled: cfg.minimizeToTray }).catch(
        () => {},
      );

      setVersion(ver);
      settingsRef.current = cfg;
      setSettings(cfg);
      setStats(recStats);
      setGames(gameList);
      setAudioDevices(devices);
      setLaunchOnStartup(startupEnabled);
      setRefreshToken((n) => n + 1);
      dismissBanner("daemon-error");
      pushBanner({
        id: "daemon-connected",
        kind: "info",
        title: "Daemon connected",
        detail: `v${ver.version} · IPC ping ${elapsed.toFixed(1)} ms`,
      });
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      if (msg.includes("superseded")) {
        return;
      }
      pushBanner({
        id: "daemon-error",
        kind: "error",
        title: "Daemon connection failed",
        detail: msg,
      });
    } finally {
      setBusy(false);
    }
  }, [dismissBanner, pushBanner]);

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
          pushBanner({
            id: `clip-saved-${event.payload.clip_id}`,
            kind: "info",
            title: "Clip saved",
            detail: `"${event.payload.title}" (${formatDurationMs(event.payload.duration_ms)})`,
          });
          setRefreshToken((n) => n + 1);
          void refreshGames();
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
      pushBanner({
        id: "daemon-disconnected",
        kind: "error",
        title: "Disconnected from pris-daemon",
        detail: "Click Reconnect to re-establish the connection.",
      });
    });

    void connectAndPing();
    return () => {
      unsubscribe();
      unsubscribeDisconnect();
      client.disconnect();
    };
  }, [connectAndPing, pushBanner, refreshGames, refreshStats]);

  // Poll recorder stats every 1s while actively recording.
  useEffect(() => {
    if (!runtime || stats?.state !== "recording") return;
    const timer = window.setInterval(() => {
      void refreshStats();
    }, 1000);
    return () => window.clearInterval(timer);
  }, [runtime, stats?.state, refreshStats]);

  // Tick countdown display smoothly while any post-roll clip is pending, pruning stale banners after 15s.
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

  const handleToggleLaunchOnStartup = useCallback(
    async (enabled: boolean) => {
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
        notify(err instanceof Error ? err.message : String(err), true);
      }
    },
    [notify, persistSettings],
  );

  const handleToggleMinimizeToTray = useCallback(
    async (enabled: boolean) => {
      try {
        await invoke("set_minimize_to_tray", { enabled });
        await persistSettings(
          { minimizeToTray: enabled },
          enabled
            ? "Closing the window will minimize Pris to the system tray"
            : "Closing the window will quit Pris",
        );
      } catch (err) {
        notify(err instanceof Error ? err.message : String(err), true);
      }
    },
    [notify, persistSettings],
  );

  const handleStartRecorder = useCallback(async () => {
    setActionBusy(true);
    try {
      const next = await clientRef.current.startRecorder();
      setStats(next);
      notify(`Replay buffer started (${next.encoderBackend})`);
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err), true);
    } finally {
      setActionBusy(false);
    }
  }, [notify]);

  const handleStopRecorder = useCallback(async () => {
    setActionBusy(true);
    try {
      const res = await clientRef.current.stopRecorder();
      setPendingClips([]);
      await Promise.all([refreshStats(), refreshGames()]);
      setRefreshToken((n) => n + 1);
      notify(
        res.flushedClips > 0
          ? `Replay buffer stopped (${res.flushedClips} pending clip(s) flushed)`
          : "Replay buffer stopped",
      );
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err), true);
    } finally {
      setActionBusy(false);
    }
  }, [notify, refreshGames, refreshStats]);

  const handleSaveClip = useCallback(async () => {
    setActionBusy(true);
    try {
      const pre = settingsRef.current?.clipWindow.preRollSec ?? 30;
      const post = settingsRef.current?.clipWindow.postRollSec ?? 0;
      const res = await clientRef.current.saveClip({
        preRollSec: pre,
        postRollSec: post,
        label: null,
      });
      if (res.status === "saved") {
        notify(`Saved clip (-${pre}s / +${post}s)`);
        setRefreshToken((n) => n + 1);
        void refreshGames();
      } else {
        notify(`Queued clip — capturing +${post}s post-roll`);
      }
      await refreshStats();
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err), true);
    } finally {
      setActionBusy(false);
    }
  }, [notify, refreshGames, refreshStats]);

  const handleOpenClipsFolder = useCallback(async () => {
    try {
      await invoke("open_clip_folder", { path: settingsRef.current?.clipFolder ?? "" });
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err), true);
    }
  }, [notify]);

  const handleOpenClip = useCallback((clip: ClipRecord) => {
    setSelectedClip(clip);
    setActiveTab("editor");
  }, []);

  const handleClipUpdated = useCallback(
    (updated: ClipRecord) => {
      setSelectedClip(updated);
      setRefreshToken((n) => n + 1);
      void refreshGames();
    },
    [refreshGames],
  );

  const handleClipCreated = useCallback(() => {
    setRefreshToken((n) => n + 1);
    void refreshGames();
  }, [refreshGames]);

  const isRecording = stats?.state === "recording";
  const hotkeyLabel = settings?.clipHotkey || "F8";

  const statusBadge = useMemo(() => {
    if (!runtime) {
      return { label: "Disconnected", className: "badge" };
    }
    if (isRecording) {
      return {
        label: stats?.activeGame
          ? `Buffering: ${stats.activeGame}`
          : "Manual Replay Buffer",
        className: "badge badge-recording",
      };
    }
    if (settings?.autoRecordGames) {
      return { label: "Auto-detecting", className: "badge badge-detecting" };
    }
    return { label: "Idle", className: "badge" };
  }, [isRecording, runtime, settings?.autoRecordGames, stats?.activeGame]);

  return (
    <div className="app-layout">
      <aside className="sidebar">
        <div className="sidebar-brand">
          <div className="brand-mark" aria-hidden="true">
            P
          </div>
          <div>
            <div className="brand-name">Pris</div>
            <div className="brand-sub">Local Game Recorder</div>
          </div>
        </div>

        <nav className="sidebar-nav" aria-label="Primary navigation">
          <button
            className={`nav-item ${activeTab === "hub" ? "active" : ""}`}
            onClick={() => setActiveTab("hub")}
          >
            <svg viewBox="0 0 24 24" className="nav-icon" aria-hidden="true">
              <path
                fill="none"
                stroke="currentColor"
                strokeWidth="1.9"
                strokeLinejoin="round"
                d="M3 5a2 2 0 0 1 2-2h5v7H3V5Zm11-2h5a2 2 0 0 1 2 2v5h-7V3ZM3 14h7v7H5a2 2 0 0 1-2-2v-5Zm11 0h7v5a2 2 0 0 1-2 2h-5v-7Z"
              />
            </svg>
            <span>Clip Hub</span>
          </button>

          {selectedClip && (
            <button
              className={`nav-item ${activeTab === "editor" ? "active" : ""}`}
              onClick={() => setActiveTab("editor")}
              title={selectedClip.title}
            >
              <svg viewBox="0 0 24 24" className="nav-icon" aria-hidden="true">
                <path
                  fill="none"
                  stroke="currentColor"
                  strokeWidth="1.9"
                  strokeLinecap="round"
                  strokeLinejoin="round"
                  d="m4 16 4-4 4 4 8-8M4 20h16"
                />
              </svg>
              <span className="nav-truncate">{selectedClip.title}</span>
            </button>
          )}

          <button
            className={`nav-item ${activeTab === "settings" ? "active" : ""}`}
            onClick={() => setActiveTab("settings")}
          >
            <svg viewBox="0 0 24 24" className="nav-icon" aria-hidden="true">
              <path
                fill="none"
                stroke="currentColor"
                strokeWidth="1.9"
                strokeLinecap="round"
                strokeLinejoin="round"
                d="M12 15a3 3 0 1 0 0-6 3 3 0 0 0 0 6Zm7.4-2.5a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V19a2 2 0 1 1-4 0v-.09a1.65 1.65 0 0 0-1-1.51 1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H4a2 2 0 1 1 0-4h.09a1.65 1.65 0 0 0 1.51-1 1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H10a1.65 1.65 0 0 0 1-1.51V4a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V10a1.65 1.65 0 0 0 1.51 1H20a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1Z"
              />
            </svg>
            <span>Settings</span>
          </button>
        </nav>

        <div className="sidebar-footer">
          <div className="daemon-pill">
            <span
              className={`status-dot ${runtime ? "online" : "offline"}`}
              aria-hidden="true"
            />
            <span className="daemon-pill-text">
              {runtime ? `v${version?.version ?? runtime.version}` : "Offline"}
            </span>
          </div>
          <button
            className="btn-secondary btn-xs btn-block"
            onClick={() => void connectAndPing()}
            disabled={busy}
          >
            {busy ? "Checking..." : runtime ? "Ping Daemon" : "Reconnect"}
          </button>
        </div>
      </aside>

      <div className="main-area">
        <header className="statusbar">
          <div className="statusbar-left">
            <span className={statusBadge.className}>{statusBadge.label}</span>
            {stats && isRecording && (
              <span className="statusbar-telemetry">
                {stats.captureFps.toFixed(0)} fps · {(stats.bufferedMs / 1000).toFixed(0)}s
                buffered
              </span>
            )}
            {pendingClips.map((p) => {
              const remainSec = Math.max(0, (p.endsAtMs - nowMs) / 1000);
              return (
                <span key={p.clipId} className="badge badge-pending">
                  Saving +{p.postRollSec}s: {remainSec.toFixed(1)}s
                </span>
              );
            })}
          </div>

          <div className="statusbar-right">
            <button
              className="btn-sm"
              onClick={() => void handleSaveClip()}
              disabled={!runtime || actionBusy || !isRecording}
              title={
                isRecording
                  ? `Save clip immediately (${hotkeyLabel})`
                  : "Start replay buffer or launch a game to save clips"
              }
            >
              Save Clip ({hotkeyLabel})
            </button>
            <button
              className="btn-secondary btn-sm"
              onClick={() => void handleOpenClipsFolder()}
            >
              Open Folder
            </button>
          </div>
        </header>

        {banners.length > 0 && (
          <section className="toast-stack" aria-live="polite">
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

        <main className="main-content">
          {activeTab === "hub" && (
            <ClipHub
              client={clientRef.current}
              runtime={runtime}
              games={games}
              refreshToken={refreshToken}
              hotkeyLabel={hotkeyLabel}
              onOpenClip={handleOpenClip}
              onOpenFolder={() => void handleOpenClipsFolder()}
              onGamesChanged={() => void refreshGames()}
              onNotify={notify}
            />
          )}

          {activeTab === "editor" && selectedClip && (
            <ClipEditor
              key={selectedClip.id}
              client={clientRef.current}
              runtime={runtime}
              clip={selectedClip}
              games={games}
              settings={settings}
              onBack={() => setActiveTab("hub")}
              onClipUpdated={handleClipUpdated}
              onClipCreated={handleClipCreated}
              onOpenClip={handleOpenClip}
              onOpenFolder={() => void handleOpenClipsFolder()}
              onNotify={notify}
            />
          )}

          {activeTab === "settings" && (
            <SettingsView
              client={clientRef.current}
              runtime={runtime}
              settings={settings}
              stats={stats}
              audioDevices={audioDevices}
              games={games}
              launchOnStartup={launchOnStartup}
              actionBusy={actionBusy}
              onPersistSettings={persistSettings}
              onToggleLaunchOnStartup={handleToggleLaunchOnStartup}
              onToggleMinimizeToTray={handleToggleMinimizeToTray}
              onRefreshAudioDevices={refreshAudioDevices}
              onStartRecorder={handleStartRecorder}
              onStopRecorder={handleStopRecorder}
              onOpenFolder={handleOpenClipsFolder}
              onGamesChanged={refreshGames}
              onNotify={notify}
            />
          )}
        </main>
      </div>
    </div>
  );
}

export default App;
