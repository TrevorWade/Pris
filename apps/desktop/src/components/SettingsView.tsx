import { useCallback, useEffect, useMemo, useState } from "react";
import type { AudioDeviceDto, PrisIpcClient, RecorderStatsResponse } from "../ipc/client";
import type { BufferBackendKind } from "../ipc/generated/BufferBackendKind";
import type { CaptureModeKind } from "../ipc/generated/CaptureModeKind";
import type { DaemonRuntimeInfo } from "../ipc/generated/DaemonRuntimeInfo";
import type { GameOverrideConfig } from "../ipc/generated/GameOverrideConfig";
import type { GameSummary } from "../ipc/generated/GameSummary";
import type { PrisSettings } from "../ipc/generated/PrisSettings";

interface SettingsViewProps {
  client: PrisIpcClient;
  runtime: DaemonRuntimeInfo | null;
  settings: PrisSettings | null;
  stats: RecorderStatsResponse | null;
  audioDevices: AudioDeviceDto[];
  games: GameSummary[];
  launchOnStartup: boolean;
  actionBusy: boolean;
  onPersistSettings: (
    patch: Partial<PrisSettings>,
    successNote?: string,
  ) => Promise<PrisSettings | null>;
  onToggleLaunchOnStartup: (enabled: boolean) => Promise<void>;
  onToggleMinimizeToTray: (enabled: boolean) => Promise<void>;
  onRefreshAudioDevices: () => Promise<void>;
  onStartRecorder: () => Promise<void>;
  onStopRecorder: () => Promise<void>;
  onOpenFolder: () => Promise<void>;
  onGamesChanged: () => Promise<void>;
  onNotify: (message: string, isError?: boolean) => void;
}

const HOTKEY_PRESETS = ["F8", "F9", "F10", "Alt+F8", "Ctrl+Shift+S"];

export function SettingsView({
  client,
  runtime,
  settings,
  stats,
  audioDevices,
  games,
  launchOnStartup,
  actionBusy,
  onPersistSettings,
  onToggleLaunchOnStartup,
  onToggleMinimizeToTray,
  onRefreshAudioDevices,
  onStartRecorder,
  onStopRecorder,
  onOpenFolder,
  onGamesChanged,
  onNotify,
}: SettingsViewProps) {
  const [clipHotkey, setClipHotkey] = useState(settings?.clipHotkey ?? "F8");
  const [preRollSec, setPreRollSec] = useState(settings?.clipWindow.preRollSec ?? 30);
  const [postRollSec, setPostRollSec] = useState(settings?.clipWindow.postRollSec ?? 0);
  const [captureMode, setCaptureMode] = useState<CaptureModeKind>(
    settings?.captureMode ?? "wgc",
  );
  const [videoFps, setVideoFps] = useState(settings?.videoFps ?? 60);
  const [videoBitrateKbps, setVideoBitrateKbps] = useState(
    settings?.videoBitrateKbps ?? 18000,
  );
  const [bufferBackend, setBufferBackend] = useState<BufferBackendKind>(
    settings?.bufferBackend ?? "memory",
  );
  const [gameGainPct, setGameGainPct] = useState(settings?.gameAudioGainPct ?? 100);
  const [micGainPct, setMicGainPct] = useState(settings?.micAudioGainPct ?? 100);
  const [noiseGateThresholdDb, setNoiseGateThresholdDb] = useState(
    settings?.micNoiseGateThresholdDb ?? -42,
  );

  // Per-game overrides state
  const [overridesMap, setOverridesMap] = useState<Record<string, GameOverrideConfig>>(
    {},
  );
  const [selectedGameId, setSelectedGameId] = useState<string>("");
  const [ovPreRoll, setOvPreRoll] = useState<string>("");
  const [ovPostRoll, setOvPostRoll] = useState<string>("");
  const [ovCaptureMode, setOvCaptureMode] = useState<string>("default");
  const [ovAutoRecord, setOvAutoRecord] = useState<string>("default");
  const [savingOverride, setSavingOverride] = useState(false);

  useEffect(() => {
    if (!settings) return;
    setClipHotkey(settings.clipHotkey || "F8");
    setPreRollSec(settings.clipWindow.preRollSec);
    setPostRollSec(settings.clipWindow.postRollSec);
    setCaptureMode(settings.captureMode);
    setVideoFps(settings.videoFps);
    setVideoBitrateKbps(settings.videoBitrateKbps);
    setBufferBackend(settings.bufferBackend);
    setGameGainPct(settings.gameAudioGainPct);
    setMicGainPct(settings.micAudioGainPct);
    setNoiseGateThresholdDb(settings.micNoiseGateThresholdDb);
  }, [settings]);

  useEffect(() => {
    if (!runtime) return;
    let active = true;
    void client
      .getGameOverrides()
      .then((map) => {
        if (active) setOverridesMap(map);
      })
      .catch(() => {});
    return () => {
      active = false;
    };
  }, [client, runtime]);

  useEffect(() => {
    if (!selectedGameId && games.length > 0) {
      setSelectedGameId(games[0].id);
    }
  }, [games, selectedGameId]);

  useEffect(() => {
    if (!selectedGameId) {
      setOvPreRoll("");
      setOvPostRoll("");
      setOvCaptureMode("default");
      setOvAutoRecord("default");
      return;
    }
    const game = games.find((g) => g.id === selectedGameId);
    const ov = overridesMap[selectedGameId] ?? game?.overrides;
    setOvPreRoll(ov?.preRollSec !== null && ov?.preRollSec !== undefined ? String(ov.preRollSec) : "");
    setOvPostRoll(
      ov?.postRollSec !== null && ov?.postRollSec !== undefined ? String(ov.postRollSec) : "",
    );
    setOvCaptureMode(ov?.captureMode ?? "default");
    setOvAutoRecord(
      ov?.autoRecord === true ? "on" : ov?.autoRecord === false ? "off" : "default",
    );
  }, [games, overridesMap, selectedGameId]);

  const outputDevices = useMemo(
    () => audioDevices.filter((d) => !d.isInput),
    [audioDevices],
  );
  const inputDevices = useMemo(
    () => audioDevices.filter((d) => d.isInput),
    [audioDevices],
  );

  const isRecording = stats?.state === "recording";

  const handleSaveHotkey = async (value: string) => {
    const cleaned = value.trim();
    if (!cleaned) return;
    setClipHotkey(cleaned);
    await onPersistSettings(
      { clipHotkey: cleaned },
      `Global clip hotkey set to ${cleaned}`,
    );
  };

  const handleSaveVideoWindow = async () => {
    if (!settings) return;
    const pre = Math.max(0, Math.min(300, Math.floor(Number(preRollSec) || 0)));
    const post = Math.max(0, Math.min(120, Math.floor(Number(postRollSec) || 0)));
    const bitrate = Math.max(1000, Math.min(100000, Math.floor(Number(videoBitrateKbps) || 18000)));
    await onPersistSettings(
      {
        captureMode,
        bufferBackend,
        videoFps,
        videoBitrateKbps: bitrate,
        clipWindow: {
          ...settings.clipWindow,
          preRollSec: pre,
          postRollSec: post,
        },
      },
      `Saved clip window (-${pre}s / +${post}s) & quality (${videoFps}fps · ${bitrate} kbps)`,
    );
  };

  const handleLiveGainChange = useCallback(
    (track: "game" | "mic", nextPct: number) => {
      if (track === "game") {
        setGameGainPct(nextPct);
      } else {
        setMicGainPct(nextPct);
      }
      if (runtime) {
        void client.setTrackGain(track, nextPct).catch(() => {});
      }
    },
    [client, runtime],
  );

  const handleCommitGain = useCallback(
    async (track: "game" | "mic", nextPct: number) => {
      if (!settings) return;
      if (track === "game" && settings.gameAudioGainPct === nextPct) return;
      if (track === "mic" && settings.micAudioGainPct === nextPct) return;
      await onPersistSettings(
        track === "game"
          ? { gameAudioGainPct: nextPct }
          : { micAudioGainPct: nextPct },
        track === "game"
          ? `Game / system audio boost saved (${nextPct}%)`
          : `Mic gain saved (${nextPct}%)`,
      );
    },
    [onPersistSettings, settings],
  );

  const handleCommitNoiseGateThreshold = async (nextDb: number) => {
    if (!settings || settings.micNoiseGateThresholdDb === nextDb) return;
    await onPersistSettings(
      { micNoiseGateThresholdDb: nextDb },
      `Mic noise gate threshold saved (${nextDb} dB)`,
    );
  };

  const handleSaveGameOverride = async () => {
    if (!runtime || !selectedGameId) return;
    setSavingOverride(true);
    try {
      const overrides: GameOverrideConfig = {
        preRollSec: ovPreRoll.trim() !== "" ? Math.max(0, Math.floor(Number(ovPreRoll) || 0)) : null,
        postRollSec:
          ovPostRoll.trim() !== "" ? Math.max(0, Math.floor(Number(ovPostRoll) || 0)) : null,
        captureMode:
          ovCaptureMode === "wgc" || ovCaptureMode === "dxgiDuplication"
            ? ovCaptureMode
            : null,
        autoRecord:
          ovAutoRecord === "on" ? true : ovAutoRecord === "off" ? false : null,
      };
      const saved = await client.updateGameOverride(selectedGameId, overrides);
      setOverridesMap((prev) => ({ ...prev, [selectedGameId]: saved }));
      await onGamesChanged();
      const name = games.find((g) => g.id === selectedGameId)?.name ?? selectedGameId;
      onNotify(`Saved per-game overrides for ${name}`);
    } catch (err) {
      onNotify(
        `Failed to save game override: ${err instanceof Error ? err.message : String(err)}`,
        true,
      );
    } finally {
      setSavingOverride(false);
    }
  };

  return (
    <section className="settings-container">
      <div className="hub-header">
        <div>
          <h1 className="page-title">Settings</h1>
          <p className="subtitle">
            Configure background auto-capture, quality, audio boost, noise gate, and per-game
            overrides
          </p>
        </div>
      </div>

      <div className="settings-grid">
        {/* 1. Background & Auto-Capture */}
        <article className="card card-wide">
          <div className="card-header">
            <h2>Background &amp; Auto-Capture</h2>
            <span className={`badge ${isRecording ? "badge-recording" : settings?.autoRecordGames ? "badge-detecting" : ""}`}>
              {!runtime
                ? "Disconnected"
                : isRecording
                  ? stats?.activeGame
                    ? `Buffering: ${stats.activeGame}`
                    : "Manual Buffer Active"
                  : settings?.autoRecordGames
                    ? "Auto-detecting"
                    : "Idle"}
            </span>
          </div>

          <div className="toggle-list">
            <label className="toggle-row">
              <input
                type="checkbox"
                checked={settings?.autoRecordGames ?? false}
                disabled={!runtime || !settings}
                onChange={(e) =>
                  void onPersistSettings(
                    { autoRecordGames: e.target.checked },
                    e.target.checked
                      ? "Auto-detect games enabled"
                      : "Auto-detect games disabled",
                  )
                }
              />
              <div>
                <span className="toggle-title">Auto-detect games &amp; buffer in background</span>
                <span className="toggle-hint">
                  Automatically starts the replay buffer when a supported game window is detected.
                </span>
              </div>
            </label>

            <label className="toggle-row">
              <input
                type="checkbox"
                checked={launchOnStartup}
                disabled={!runtime || !settings}
                onChange={(e) => void onToggleLaunchOnStartup(e.target.checked)}
              />
              <div>
                <span className="toggle-title">Launch on Windows startup</span>
                <span className="toggle-hint">
                  Starts Pris quietly in the system tray when you sign into Windows.
                </span>
              </div>
            </label>

            <label className="toggle-row">
              <input
                type="checkbox"
                checked={settings?.minimizeToTray ?? true}
                disabled={!runtime || !settings}
                onChange={(e) => void onToggleMinimizeToTray(e.target.checked)}
              />
              <div>
                <span className="toggle-title">Minimize to system tray on close</span>
                <span className="toggle-hint">
                  Keeps buffering and global hotkey clipping active when you close the window.
                </span>
              </div>
            </label>

            <label className="toggle-row">
              <input
                type="checkbox"
                checked={settings?.desktopFallback ?? true}
                disabled={!runtime || !settings}
                onChange={(e) =>
                  void onPersistSettings(
                    { desktopFallback: e.target.checked },
                    e.target.checked
                      ? "Desktop fallback enabled"
                      : "Desktop fallback disabled",
                  )
                }
              />
              <div>
                <span className="toggle-title">Desktop capture fallback</span>
                <span className="toggle-hint">
                  Falls back to monitor capture if a game blocks window capture.
                </span>
              </div>
            </label>
          </div>

          <div className="settings-divider" />

          <div className="hotkey-row">
            <label className="field">
              <span>Global Clip Hotkey</span>
              <input
                type="text"
                className="field-text-medium"
                value={clipHotkey}
                disabled={!runtime || !settings}
                onChange={(e) => setClipHotkey(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === "Enter") void handleSaveHotkey(clipHotkey);
                }}
              />
            </label>
            <button
              className="btn-secondary btn-sm"
              disabled={!runtime || !settings}
              onClick={() => void handleSaveHotkey(clipHotkey)}
            >
              Apply Hotkey
            </button>
            <div className="preset-chips">
              {HOTKEY_PRESETS.map((preset) => (
                <button
                  key={preset}
                  className={`preset-chip ${clipHotkey === preset ? "active" : ""}`}
                  disabled={!runtime || !settings}
                  onClick={() => void handleSaveHotkey(preset)}
                >
                  {preset}
                </button>
              ))}
            </div>
          </div>

          <div className="settings-divider" />

          <div className="controls-row">
            <button
              className="btn-success"
              onClick={() => void onStartRecorder()}
              disabled={!runtime || actionBusy || isRecording}
            >
              Start Replay Buffer
            </button>
            <button
              className="btn-danger"
              onClick={() => void onStopRecorder()}
              disabled={!runtime || actionBusy || !isRecording}
            >
              Stop Replay Buffer
            </button>
          </div>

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

        {/* 2. Clip Window & Video Quality */}
        <article className="card card-wide">
          <div className="card-header">
            <h2>Clip Window &amp; Video Quality</h2>
            <button
              className="btn-sm"
              disabled={!runtime || !settings}
              onClick={() => void handleSaveVideoWindow()}
            >
              Save Quality Settings
            </button>
          </div>

          <div className="controls-row">
            <label className="field">
              <span>Pre-roll (s)</span>
              <input
                type="number"
                min={0}
                max={300}
                value={preRollSec}
                disabled={!runtime || !settings}
                onChange={(e) => setPreRollSec(Math.max(0, Number(e.target.value) || 0))}
              />
            </label>

            <label className="field">
              <span>Post-roll (s)</span>
              <input
                type="number"
                min={0}
                max={120}
                value={postRollSec}
                disabled={!runtime || !settings}
                onChange={(e) => setPostRollSec(Math.max(0, Number(e.target.value) || 0))}
              />
            </label>

            <label className="field field-select">
              <span>Capture Mode</span>
              <select
                value={captureMode}
                disabled={!runtime || !settings}
                onChange={(e) => setCaptureMode(e.target.value as CaptureModeKind)}
              >
                <option value="wgc">Windows Graphics Capture (wgc)</option>
                <option value="dxgiDuplication">DXGI Duplication (dxgiDuplication)</option>
              </select>
            </label>

            <label className="field field-select">
              <span>FPS</span>
              <select
                value={videoFps}
                disabled={!runtime || !settings}
                onChange={(e) => setVideoFps(Number(e.target.value))}
              >
                <option value={30}>30 fps</option>
                <option value={60}>60 fps</option>
              </select>
            </label>

            <label className="field">
              <span>Bitrate (kbps)</span>
              <input
                type="number"
                min={1000}
                max={100000}
                step={500}
                value={videoBitrateKbps}
                disabled={!runtime || !settings}
                onChange={(e) => setVideoBitrateKbps(Number(e.target.value) || 18000)}
              />
            </label>

            <label className="field field-select">
              <span>Buffer Backend</span>
              <select
                value={bufferBackend}
                disabled={!runtime || !settings}
                onChange={(e) => setBufferBackend(e.target.value as BufferBackendKind)}
              >
                <option value="memory">In-memory (memory)</option>
                <option value="mmap">Memory-mapped file (mmap)</option>
              </select>
            </label>
          </div>

          <div className="folder-row">
            <div className="folder-path-box">
              <span className="stat-label">Clips Folder</span>
              <code className="folder-path-code">{settings?.clipFolder || "—"}</code>
            </div>
            <button className="btn-secondary btn-sm" onClick={() => void onOpenFolder()}>
              Open Folder
            </button>
          </div>
        </article>

        {/* 3. Audio Routing, Boost & Mic Noise Gate */}
        <article className="card card-wide">
          <div className="card-header">
            <h2>Audio Routing, Boost &amp; Mic Noise Gate</h2>
            <button
              className="btn-secondary btn-sm"
              onClick={() => void onRefreshAudioDevices()}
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
                onChange={(e) =>
                  void onPersistSettings(
                    { audioOutputDeviceId: e.target.value || null },
                    e.target.value
                      ? "Updated output audio device"
                      : "Switched to default output device",
                  )
                }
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
              <span>Microphone Device</span>
              <select
                value={settings?.audioInputDeviceId ?? ""}
                disabled={!runtime || !settings}
                onChange={(e) =>
                  void onPersistSettings(
                    { audioInputDeviceId: e.target.value || null },
                    e.target.value
                      ? "Updated microphone device"
                      : "Switched to default microphone",
                  )
                }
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
              onChange={(e) =>
                void onPersistSettings(
                  { captureGameAudioOnly: e.target.checked },
                  e.target.checked
                    ? "Per-process game audio capture enabled (when supported)"
                    : "Full system output capture enabled",
                )
              }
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
                max={800}
                step={10}
                value={gameGainPct}
                disabled={!runtime || !settings}
                onChange={(e) => handleLiveGainChange("game", Number(e.target.value))}
                onPointerUp={(e) =>
                  void handleCommitGain("game", Number(e.currentTarget.value))
                }
                onKeyUp={(e) =>
                  void handleCommitGain("game", Number(e.currentTarget.value))
                }
                onBlur={(e) =>
                  void handleCommitGain("game", Number(e.currentTarget.value))
                }
              />
              <span className="toggle-hint">
                Up to 800% boost for quiet wireless headsets and low in-game volume.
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
                max={400}
                step={5}
                value={micGainPct}
                disabled={!runtime || !settings}
                onChange={(e) => handleLiveGainChange("mic", Number(e.target.value))}
                onPointerUp={(e) =>
                  void handleCommitGain("mic", Number(e.currentTarget.value))
                }
                onKeyUp={(e) =>
                  void handleCommitGain("mic", Number(e.currentTarget.value))
                }
                onBlur={(e) =>
                  void handleCommitGain("mic", Number(e.currentTarget.value))
                }
              />
              <span className="toggle-hint">
                Applied live to your microphone track and persisted for future clips.
              </span>
            </label>
          </div>

          <div className="settings-divider" />

          <label className="toggle-row">
            <input
              type="checkbox"
              checked={settings?.micNoiseGateEnabled ?? false}
              disabled={!runtime || !settings}
              onChange={(e) =>
                void onPersistSettings(
                  { micNoiseGateEnabled: e.target.checked },
                  e.target.checked
                    ? "Mic noise gate enabled by default"
                    : "Mic noise gate disabled by default",
                )
              }
            />
            <div>
              <span className="toggle-title">Mic Noise Gate</span>
              <span className="toggle-hint">
                Suppresses background noise and keyboard clicks below the threshold during clip
                exports.
              </span>
            </div>
          </label>

          <div className="slider-field" style={{ marginTop: 12 }}>
            <div className="slider-header">
              <span>Noise Gate Threshold</span>
              <span className="slider-value">{noiseGateThresholdDb} dB</span>
            </div>
            <input
              type="range"
              min={-60}
              max={-20}
              step={1}
              value={noiseGateThresholdDb}
              disabled={!runtime || !settings || !settings.micNoiseGateEnabled}
              onChange={(e) => setNoiseGateThresholdDb(Number(e.target.value))}
              onPointerUp={(e) =>
                void handleCommitNoiseGateThreshold(Number(e.currentTarget.value))
              }
              onKeyUp={(e) =>
                void handleCommitNoiseGateThreshold(Number(e.currentTarget.value))
              }
              onBlur={(e) =>
                void handleCommitNoiseGateThreshold(Number(e.currentTarget.value))
              }
            />
          </div>
        </article>

        {/* 4. Per-Game Overrides */}
        <article className="card card-wide">
          <div className="card-header">
            <h2>Per-Game Overrides</h2>
            <button
              className="btn-sm"
              disabled={!runtime || !selectedGameId || savingOverride}
              onClick={() => void handleSaveGameOverride()}
            >
              {savingOverride ? "Saving..." : "Save Game Override"}
            </button>
          </div>

          {games.length === 0 ? (
            <p className="muted">
              No games detected in your library yet. Record a clip or scan your Clips folder to
              configure per-game overrides.
            </p>
          ) : (
            <div className="controls-row">
              <label className="field field-select">
                <span>Game</span>
                <select
                  value={selectedGameId}
                  onChange={(e) => setSelectedGameId(e.target.value)}
                >
                  {games.map((g) => (
                    <option key={g.id} value={g.id}>
                      {g.name} ({g.clipCount})
                    </option>
                  ))}
                </select>
              </label>

              <label className="field">
                <span>Pre-roll (s)</span>
                <input
                  type="number"
                  min={0}
                  max={300}
                  placeholder="Default"
                  value={ovPreRoll}
                  onChange={(e) => setOvPreRoll(e.target.value)}
                />
              </label>

              <label className="field">
                <span>Post-roll (s)</span>
                <input
                  type="number"
                  min={0}
                  max={120}
                  placeholder="Default"
                  value={ovPostRoll}
                  onChange={(e) => setOvPostRoll(e.target.value)}
                />
              </label>

              <label className="field field-select">
                <span>Capture Mode</span>
                <select
                  value={ovCaptureMode}
                  onChange={(e) => setOvCaptureMode(e.target.value)}
                >
                  <option value="default">Default</option>
                  <option value="wgc">wgc</option>
                  <option value="dxgiDuplication">dxgiDuplication</option>
                </select>
              </label>

              <label className="field field-select">
                <span>Auto-record</span>
                <select
                  value={ovAutoRecord}
                  onChange={(e) => setOvAutoRecord(e.target.value)}
                >
                  <option value="default">Default</option>
                  <option value="on">On</option>
                  <option value="off">Off</option>
                </select>
              </label>
            </div>
          )}
        </article>
      </div>
    </section>
  );
}
