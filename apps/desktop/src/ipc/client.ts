import type { DaemonRuntimeInfo } from "./generated/DaemonRuntimeInfo";
import type { DaemonStatusResponse } from "./generated/DaemonStatusResponse";
import type { DaemonVersionResponse } from "./generated/DaemonVersionResponse";
import type { PrisSettings } from "./generated/PrisSettings";

interface JsonRpcResponse<T> {
  jsonrpc: "2.0";
  id: number;
  result?: T;
  error?: { code: number; message: string };
}

export class PrisIpcClient {
  private ws: WebSocket | null = null;
  private nextId = 1;
  private pending = new Map<
    number,
    { resolve: (value: unknown) => void; reject: (reason: unknown) => void }
  >();

  async connect(info: DaemonRuntimeInfo): Promise<void> {
    if (this.ws && this.ws.readyState === WebSocket.OPEN) {
      return;
    }

    const url = `${info.wsUrl}?token=${encodeURIComponent(info.token)}`;
    await new Promise<void>((resolve, reject) => {
      const socket = new WebSocket(url);
      socket.onopen = () => {
        this.ws = socket;
        resolve();
      };
      socket.onerror = () => reject(new Error("Failed to connect to pris-daemon WebSocket"));
      socket.onmessage = (event) => {
        const msg = JSON.parse(String(event.data)) as JsonRpcResponse<unknown>;
        const entry = this.pending.get(msg.id);
        if (!entry) return;
        this.pending.delete(msg.id);
        if (msg.error) {
          entry.reject(new Error(`${msg.error.code}: ${msg.error.message}`));
        } else {
          entry.resolve(msg.result);
        }
      };
      socket.onclose = () => {
        this.ws = null;
      };
    });
  }

  disconnect(): void {
    this.ws?.close();
    this.ws = null;
  }

  private call<T>(method: string, params?: unknown): Promise<T> {
    if (!this.ws || this.ws.readyState !== WebSocket.OPEN) {
      return Promise.reject(new Error("Daemon WebSocket is not connected"));
    }
    const id = this.nextId++;
    const payload = JSON.stringify({ jsonrpc: "2.0", id, method, params });
    return new Promise<T>((resolve, reject) => {
      this.pending.set(id, {
        resolve: resolve as (v: unknown) => void,
        reject,
      });
      this.ws!.send(payload);
    });
  }

  version(): Promise<DaemonVersionResponse> {
    return this.call<DaemonVersionResponse>("daemon.version");
  }

  status(): Promise<DaemonStatusResponse> {
    return this.call<DaemonStatusResponse>("daemon.status");
  }

  getSettings(): Promise<PrisSettings> {
    return this.call<PrisSettings>("settings.get");
  }
}
