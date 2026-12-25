import type { ClipRecord } from "./generated/ClipRecord";
import type { DaemonRuntimeInfo } from "./generated/DaemonRuntimeInfo";
import type { DaemonStatusResponse } from "./generated/DaemonStatusResponse";
import type { DaemonVersionResponse } from "./generated/DaemonVersionResponse";
import type { GameOverrideConfig } from "./generated/GameOverrideConfig";
import type { GameSummary } from "./generated/GameSummary";
import type { GenerateStoryboardParams } from "./generated/GenerateStoryboardParams";
import type { GenerateThumbnailParams } from "./generated/GenerateThumbnailParams";
import type { PrisEvent } from "./generated/PrisEvent";
import type { PrisSettings } from "./generated/PrisSettings";
import type { RecorderStateKind } from "./generated/RecorderStateKind";
import type { SaveClipParams } from "./generated/SaveClipParams";
import type { TrimClipParams } from "./generated/TrimClipParams";
import type { UpdateClipParams } from "./generated/UpdateClipParams";

export interface StartRecorderParams {
  synthetic?: boolean | null;
  clipFolder?: string | null;
  preRollSec?: number | null;
  postRollSec?: number | null;
}

export interface RecorderStatsResponse {
  state: RecorderStateKind;
  activeGame: string | null;
  captureFps: number;
  encodeFps: number;
  droppedFrames: number;
  bufferedMs: number;
  capacityMs: number;
  pendingClips: number;
  encoderBackend: string;
  bufferBackend: string;
  synthetic: boolean;
}

export interface StopRecorderResponse {
  stopped: boolean;
  flushedClips: number;
}

export interface SaveClipResponse {
  clipId: string;
  status: string;
  triggerAtMs: number;
  preRollMs: number;
  postRollMs: number;
  filePath: string | null;
  clip: ClipRecord | null;
}

export interface AudioDeviceDto {
  id: string;
  name: string;
  isInput: boolean;
  isDefault: boolean;
}

export interface AudioProcessSessionDto {
  pid: number;
  processName: string;
  displayName: string;
  active: boolean;
}

export interface SetTargetParams {
  pid?: number | null;
  hwnd?: number | null;
  gameId?: string | null;
  gameName?: string | null;
  clear?: boolean;
}

export interface ListClipsParams {
  limit?: number;
  offset?: number;
  gameId?: string | null;
  search?: string | null;
  includeDeleted?: boolean;
  sort?: string | null;
}

export interface UpdateClipResponse {
  clip: ClipRecord;
  tags: string[];
}

export interface DeleteClipResponse {
  deleted: boolean;
  permanent: boolean;
}

export interface RestoreClipResponse {
  restored: boolean;
}

export interface GenerateThumbnailResponse {
  clipId: string;
  thumbnailPath: string;
}

export interface GenerateStoryboardResponse {
  clipId: string;
  storyboardPath: string;
}

export interface ImportFolderResponse {
  imported: number;
  pruned?: number;
  clips: ClipRecord[];
}

export type PrisEventHandler = (event: PrisEvent, method: string) => void;

interface JsonRpcMessage<T> {
  jsonrpc: "2.0";
  id?: number | string | null;
  method?: string;
  params?: unknown;
  result?: T;
  error?: { code: number; message: string };
}

function appendMediaToken(url: string, token: string): string {
  return `${url}?token=${encodeURIComponent(token)}`;
}

export function buildClipVideoUrl(
  runtime: DaemonRuntimeInfo | null,
  clipId: string,
): string | null {
  if (!runtime?.mediaBaseUrl) return null;
  const base = runtime.mediaBaseUrl.replace(/\/+$/, "");
  return appendMediaToken(`${base}/media/clip/${encodeURIComponent(clipId)}`, runtime.token);
}

export function buildClipTrackUrl(
  runtime: DaemonRuntimeInfo | null,
  clipId: string,
  trackId: number,
): string | null {
  if (!runtime?.mediaBaseUrl) return null;
  const base = runtime.mediaBaseUrl.replace(/\/+$/, "");
  return appendMediaToken(
    `${base}/media/clip/${encodeURIComponent(clipId)}/track/${encodeURIComponent(String(trackId))}`,
    runtime.token,
  );
}

export function buildClipThumbUrl(
  runtime: DaemonRuntimeInfo | null,
  clipId: string,
): string | null {
  if (!runtime?.mediaBaseUrl) return null;
  const base = runtime.mediaBaseUrl.replace(/\/+$/, "");
  return appendMediaToken(`${base}/media/thumb/${encodeURIComponent(clipId)}`, runtime.token);
}

export function buildClipStoryboardUrl(
  runtime: DaemonRuntimeInfo | null,
  clipId: string,
): string | null {
  if (!runtime?.mediaBaseUrl) return null;
  const base = runtime.mediaBaseUrl.replace(/\/+$/, "");
  return appendMediaToken(
    `${base}/media/storyboard/${encodeURIComponent(clipId)}`,
    runtime.token,
  );
}

export class PrisIpcClient {
  private ws: WebSocket | null = null;
  private connectingSocket: WebSocket | null = null;
  private connectingReject: ((reason: Error) => void) | null = null;
  private connectedUrl: string | null = null;
  private connectedToken: string | null = null;
  private nextId = 1;
  private pending = new Map<
    number,
    { resolve: (value: unknown) => void; reject: (reason: unknown) => void }
  >();
  private eventHandlers = new Set<PrisEventHandler>();
  private disconnectHandlers = new Set<() => void>();

  onEvent(handler: PrisEventHandler): () => void {
    this.eventHandlers.add(handler);
    return () => {
      this.eventHandlers.delete(handler);
    };
  }

  onDisconnect(handler: () => void): () => void {
    this.disconnectHandlers.add(handler);
    return () => {
      this.disconnectHandlers.delete(handler);
    };
  }

  async connect(info: DaemonRuntimeInfo): Promise<void> {
    if (
      this.ws &&
      this.ws.readyState === WebSocket.OPEN &&
      this.connectedUrl === info.wsUrl &&
      this.connectedToken === info.token
    ) {
      return;
    }

    if (this.connectingSocket) {
      const stale = this.connectingSocket;
      const staleReject = this.connectingReject;
      this.connectingSocket = null;
      this.connectingReject = null;
      stale.close();
      staleReject?.(new Error("Daemon WebSocket connection superseded"));
    }

    if (this.ws) {
      const old = this.ws;
      this.ws = null;
      this.connectedUrl = null;
      this.connectedToken = null;
      for (const entry of this.pending.values()) {
        entry.reject(new Error("Daemon WebSocket reconnecting"));
      }
      this.pending.clear();
      old.close();
    }

    const url = `${info.wsUrl}?token=${encodeURIComponent(info.token)}`;
    await new Promise<void>((resolve, reject) => {
      const socket = new WebSocket(url);
      this.connectingSocket = socket;
      this.connectingReject = (err) => reject(err);
      let opened = false;
      socket.onopen = () => {
        if (this.connectingSocket !== socket) {
          socket.close();
          return;
        }
        this.connectingSocket = null;
        this.connectingReject = null;
        opened = true;
        this.ws = socket;
        this.connectedUrl = info.wsUrl;
        this.connectedToken = info.token;
        resolve();
      };
      socket.onerror = () => {
        if (this.connectingSocket === socket) {
          this.connectingSocket = null;
          this.connectingReject = null;
        }
        if (!opened) {
          reject(new Error("Failed to connect to pris-daemon WebSocket"));
        }
      };
      socket.onmessage = (event) => {
        let msg: JsonRpcMessage<unknown>;
        try {
          msg = JSON.parse(String(event.data)) as JsonRpcMessage<unknown>;
        } catch (err) {
          console.warn("Ignoring malformed JSON-RPC message from pris-daemon:", err);
          return;
        }
        if (msg.method && msg.id === undefined) {
          const payload = msg.params as PrisEvent | undefined;
          if (payload && typeof payload === "object" && "type" in payload) {
            for (const handler of this.eventHandlers) {
              handler(payload, msg.method);
            }
          }
          return;
        }
        if (typeof msg.id !== "number") return;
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
        if (this.connectingSocket === socket) {
          this.connectingSocket = null;
          const staleReject = this.connectingReject;
          this.connectingReject = null;
          staleReject?.(new Error("Daemon WebSocket closed before opening"));
        }
        if (this.ws === socket) {
          this.ws = null;
          this.connectedUrl = null;
          this.connectedToken = null;
          for (const entry of this.pending.values()) {
            entry.reject(new Error("Daemon WebSocket disconnected"));
          }
          this.pending.clear();
          for (const handler of this.disconnectHandlers) {
            handler();
          }
        }
      };
    });
  }

  disconnect(): void {
    if (this.connectingSocket) {
      const pendingSocket = this.connectingSocket;
      const staleReject = this.connectingReject;
      this.connectingSocket = null;
      this.connectingReject = null;
      pendingSocket.close();
      staleReject?.(new Error("Daemon WebSocket disconnected"));
    }
    const current = this.ws;
    this.ws = null;
    this.connectedUrl = null;
    this.connectedToken = null;
    for (const entry of this.pending.values()) {
      entry.reject(new Error("Daemon WebSocket disconnected"));
    }
    this.pending.clear();
    current?.close();
  }

  private call<T>(method: string, params?: unknown): Promise<T> {
    if (!this.ws || this.ws.readyState !== WebSocket.OPEN) {
      return Promise.reject(new Error("Daemon WebSocket is not connected"));
    }
    const id = this.nextId++;
    const payload = JSON.stringify(
      { jsonrpc: "2.0", id, method, params },
      (_key, value: unknown) => (typeof value === "bigint" ? Number(value) : value),
    );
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

  updateSettings(settings: PrisSettings): Promise<PrisSettings> {
    return this.call<PrisSettings>("settings.update", settings);
  }

  getGameOverrides(): Promise<Record<string, GameOverrideConfig>> {
    return this.call<Record<string, GameOverrideConfig>>("settings.getGameOverrides");
  }

  updateGameOverride(
    gameId: string,
    overrides: GameOverrideConfig,
  ): Promise<GameOverrideConfig> {
    return this.call<GameOverrideConfig>("settings.updateGameOverride", {
      gameId,
      overrides,
    });
  }

  startRecorder(params?: StartRecorderParams): Promise<RecorderStatsResponse> {
    return this.call<RecorderStatsResponse>("recorder.start", params);
  }

  stopRecorder(): Promise<StopRecorderResponse> {
    return this.call<StopRecorderResponse>("recorder.stop");
  }

  saveClip(params: SaveClipParams): Promise<SaveClipResponse> {
    return this.call<SaveClipResponse>("recorder.saveClip", params);
  }

  getRecorderStats(): Promise<RecorderStatsResponse> {
    return this.call<RecorderStatsResponse>("recorder.getStats");
  }

  listClips(params: ListClipsParams = {}): Promise<ClipRecord[]> {
    return this.call<ClipRecord[]>("library.listClips", {
      limit: params.limit ?? 100,
      offset: params.offset ?? 0,
      gameId: params.gameId ?? null,
      search: params.search ?? null,
      includeDeleted: params.includeDeleted ?? false,
      sort: params.sort ?? "newest",
    });
  }

  listGames(): Promise<GameSummary[]> {
    return this.call<GameSummary[]>("library.listGames");
  }

  getClip(id: string): Promise<ClipRecord | null> {
    return this.call<ClipRecord | null>("library.getClip", { id });
  }

  getClipTags(id: string): Promise<string[]> {
    return this.call<string[]>("library.getClipTags", { id });
  }

  updateClip(params: UpdateClipParams): Promise<UpdateClipResponse> {
    return this.call<UpdateClipResponse>("library.updateClip", params);
  }

  deleteClip(id: string, permanent = false): Promise<DeleteClipResponse> {
    return this.call<DeleteClipResponse>("library.deleteClip", { id, permanent });
  }

  restoreClip(id: string): Promise<RestoreClipResponse> {
    return this.call<RestoreClipResponse>("library.restoreClip", { id });
  }

  trimClip(params: TrimClipParams): Promise<ClipRecord> {
    return this.call<ClipRecord>("library.trimClip", params);
  }

  generateThumbnail(params: GenerateThumbnailParams): Promise<GenerateThumbnailResponse> {
    return this.call<GenerateThumbnailResponse>("library.generateThumbnail", params);
  }

  generateStoryboard(
    params: GenerateStoryboardParams,
  ): Promise<GenerateStoryboardResponse> {
    return this.call<GenerateStoryboardResponse>("library.generateStoryboard", params);
  }

  importFolder(): Promise<ImportFolderResponse> {
    return this.call<ImportFolderResponse>("library.importFolder");
  }

  listAudioDevices(): Promise<AudioDeviceDto[]> {
    return this.call<AudioDeviceDto[]>("audio.listDevices");
  }

  listProcessSessions(): Promise<AudioProcessSessionDto[]> {
    return this.call<AudioProcessSessionDto[]>("audio.listProcessSessions");
  }

  setTrackGain(track: "game" | "mic", gainPct: number): Promise<void> {
    return this.call<void>("audio.setTrackGain", { track, gainPct });
  }

  setTarget(params: SetTargetParams): Promise<void> {
    return this.call<void>("recorder.setTarget", params);
  }
}
