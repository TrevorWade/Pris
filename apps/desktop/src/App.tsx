import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { PrisIpcClient, type RecorderStatsResponse } from "./ipc/client";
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
  return `${(bytes / (1024 * 1024)).toFixed(2)} MB`;
}

export function App() {
  const clientRef = useRef(new PrisIpcClient());
  const [runtime, setRuntime] = useState<DaemonRuntimeInfo | null>(null);
  const [version, setVersion] = useState<DaemonVersionResponse | null>(null);
  const [settings, setSettings] = useState<PrisSettings | null>(null);
  const [stats, setStats] = useState<RecorderStatsResponse | null>(null);
  const [clips, setClips] = useState<ClipRecord[]>([]);
  const [preRollSec, setPreRollSec] = useState<number>(30);
  const [postRollSec, setPostRollSec] = useState<number>(0);
  const [pendingClips, setPendingClips] = useState<PendingClipBanner[]>([]);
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

  const connectAndPing = useCallback(async () => {
    setBusy(true);
    setError(null);
    try {
      const info = await invoke<DaemonRuntimeInfo>("ensure_daemon_running");
      setRuntime(info);
      const started = performance.now();
      await clientRef.current.connect(info);
      const [ver, cfg, recStats, clipList] = await Promise.all([
        clientRef.current.version(),
        clientRef.current.getSettings(),
        clientRef.current.getRecorderStats(),
        clientRef.current.listClips(25, 0),
      ]);
      const elapsed = Math.max(0.1, performance.now() - started);
      setVersion(ver);
      setSettings(cfg);
      setPreRollSec(cfg.clipWindow.preRollSec);
      setPostRollSec(cfg.clipWindow.postRollSec);
      setStats(recStats);
      setClips(clipList);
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
  }, [connectAndPing, refreshClips, refreshStats]);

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
      setNowMs(Date.now());
    }, 200);
    return () => window.clearInterval(timer);
  }, [pendingClips.length]);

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
    setActionError(null);
    setActionNote(null);
    try {
      const pre = Math.max(0, Math.floor(Number.isFinite(preRollSec) ? preRollSec : 0));
      const post = Math.max(0, Math.floor(Number.isFinite(postRollSec) ? postRollSec : 0));
      const updated = await clientRef.current.updateSettings({
        ...settings,
        clipWindow: {
          ...settings.clipWindow,
          preRollSec: pre,
          postRollSec: post,
        },
      });
      setSettings(updated);
      setPreRollSec(updated.clipWindow.preRollSec);
      setPostRollSec(updated.clipWindow.postRollSec);
      setActionNote(`Saved default clip window (-${pre}s / +${post}s) for Save Clip and F8`);
    } catch (err) {
      setActionError(err instanceof Error ? err.message : String(err));
    } finally {
      setActionBusy(false);
    }
  }, [postRollSec, preRollSec, settings]);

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

  const isRecording = stats?.state === "recording";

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
            <h2>Recorder Controls</h2>
            <span className={`badge ${isRecording ? "badge-recording" : ""}`}>
              {stats ? stats.state : "disconnected"}
            </span>
          </div>

          <p className="muted">
            Buffers silently in memory/disk — nothing is saved until you click{" "}
            <strong>Save Clip</strong> or press <code>F8</code>. You don&apos;t need to wait the
            full pre-roll or stop buffering to save a clip.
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
            <div style={{ display: "flex", gap: "8px" }}>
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
              press <code>F8</code>).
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
