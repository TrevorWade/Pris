import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { PrisIpcClient } from "./ipc/client";
import type { DaemonRuntimeInfo } from "./ipc/generated/DaemonRuntimeInfo";
import type { DaemonVersionResponse } from "./ipc/generated/DaemonVersionResponse";
import type { PrisSettings } from "./ipc/generated/PrisSettings";

export function App() {
  const clientRef = useRef(new PrisIpcClient());
  const [runtime, setRuntime] = useState<DaemonRuntimeInfo | null>(null);
  const [version, setVersion] = useState<DaemonVersionResponse | null>(null);
  const [settings, setSettings] = useState<PrisSettings | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [lastPing, setLastPing] = useState<{
    time: string;
    latencyMs: string;
    count: number;
  } | null>(null);

  const connectAndPing = useCallback(async () => {
    setBusy(true);
    setError(null);
    try {
      const info = await invoke<DaemonRuntimeInfo | null>("get_daemon_runtime_info");
      setRuntime(info);
      if (!info) {
        setVersion(null);
        setSettings(null);
        setLastPing(null);
        return;
      }
      const started = performance.now();
      await clientRef.current.connect(info);
      const [ver, cfg] = await Promise.all([
        clientRef.current.version(),
        clientRef.current.getSettings(),
      ]);
      const elapsed = Math.max(0.1, performance.now() - started);
      setVersion(ver);
      setSettings(cfg);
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
    void connectAndPing();
    return () => client.disconnect();
  }, [connectAndPing]);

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
              <dd>{version ? `${version.version} (IPC v${version.protocolVersion})` : runtime.version}</dd>
              <dt>Last Ping</dt>
              <dd>
                {lastPing
                  ? `#${lastPing.count} · ${lastPing.time} (${lastPing.latencyMs} ms)`
                  : "—"}
              </dd>
            </dl>
          ) : (
            <p className="muted">
              No active <code>pris-daemon</code> detected. Start it with{" "}
              <code>cargo run -p pris-daemon -- run</code>.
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
      </section>
    </main>
  );
}

export default App;
