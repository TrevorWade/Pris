import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type PointerEvent as ReactPointerEvent,
} from "react";
import {
  buildClipStoryboardUrl,
  buildClipTrackUrl,
  buildClipVideoUrl,
  type PrisIpcClient,
} from "../ipc/client";
import type { AudioTrackEdit } from "../ipc/generated/AudioTrackEdit";
import type { ClipRecord } from "../ipc/generated/ClipRecord";
import type { DaemonRuntimeInfo } from "../ipc/generated/DaemonRuntimeInfo";
import type { GameSummary } from "../ipc/generated/GameSummary";
import type { PrisSettings } from "../ipc/generated/PrisSettings";

interface ClipEditorProps {
  client: PrisIpcClient;
  runtime: DaemonRuntimeInfo | null;
  clip: ClipRecord;
  games: GameSummary[];
  settings: PrisSettings | null;
  onBack: () => void;
  onClipUpdated: (clip: ClipRecord) => void;
  onClipCreated: (clip: ClipRecord) => void;
  onOpenClip: (clip: ClipRecord) => void;
  onOpenFolder: () => void;
  onNotify: (message: string, isError?: boolean) => void;
}

interface ParsedAudioTrack {
  trackId: number;
  name: string;
  sampleRate?: number;
  channels?: number;
  codec?: string;
  packetCount?: number;
}

interface TimelineSegment {
  id: string;
  startMs: number;
  endMs: number;
  kept: boolean;
}

interface TrackMixState {
  gainPct: number;
  muted: boolean;
  solo: boolean;
}

function parseAudioTracks(json: string): ParsedAudioTrack[] {
  if (!json) return [];
  try {
    const raw = JSON.parse(json) as unknown;
    if (!Array.isArray(raw)) return [];
    const tracks: ParsedAudioTrack[] = [];
    for (const item of raw) {
      if (!item || typeof item !== "object") continue;
      const obj = item as Record<string, unknown>;
      const trackId = Number(obj.trackId);
      if (!Number.isFinite(trackId)) continue;
      tracks.push({
        trackId,
        name: typeof obj.name === "string" && obj.name.trim() ? obj.name : `Track ${trackId}`,
        sampleRate: typeof obj.sampleRate === "number" ? obj.sampleRate : undefined,
        channels: typeof obj.channels === "number" ? obj.channels : undefined,
        codec: typeof obj.codec === "string" ? obj.codec : undefined,
        packetCount: typeof obj.packetCount === "number" ? obj.packetCount : undefined,
      });
    }
    return tracks;
  } catch {
    return [];
  }
}

function formatClockMs(ms: number): string {
  const clamped = Math.max(0, ms);
  const totalSec = clamped / 1000;
  const mins = Math.floor(totalSec / 60);
  const secs = Math.floor(totalSec % 60);
  const tenths = Math.floor((clamped % 1000) / 100);
  return `${mins}:${secs.toString().padStart(2, "0")}.${tenths}`;
}

function isEditableElement(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) return false;
  const tag = target.tagName;
  return (
    tag === "INPUT" ||
    tag === "TEXTAREA" ||
    tag === "SELECT" ||
    target.isContentEditable
  );
}

const SPEED_OPTIONS = [0.5, 1, 1.5, 2];

export function ClipEditor({
  client,
  runtime,
  clip,
  games,
  settings,
  onBack,
  onClipUpdated,
  onClipCreated,
  onOpenClip,
  onOpenFolder,
  onNotify,
}: ClipEditorProps) {
  const playerShellRef = useRef<HTMLDivElement | null>(null);
  const videoRef = useRef<HTMLVideoElement | null>(null);
  const trackRefs = useRef<Map<number, HTMLAudioElement>>(new Map());
  const audioCtxRef = useRef<AudioContext | null>(null);
  const wiredNodesRef = useRef<
    Map<number, { el: HTMLAudioElement; gain: GainNode }>
  >(new Map());
  const timelineRef = useRef<HTMLDivElement | null>(null);
  const dragModeRef = useRef<"playhead" | "in" | "out" | null>(null);
  const dragStartXRef = useRef<number>(0);
  const dragMovedRef = useRef<boolean>(false);
  const nextSegIdRef = useRef(1);

  const initialDurationMs = Math.max(500, Number(clip.durationMs) || 500);

  const [title, setTitle] = useState(clip.title);
  const [gameId, setGameId] = useState(clip.gameId ?? "");
  const [tagsInput, setTagsInput] = useState("");
  const [savingMeta, setSavingMeta] = useState(false);

  const [durationMs, setDurationMs] = useState(initialDurationMs);
  const [currentTimeMs, setCurrentTimeMs] = useState(0);
  const [isPlaying, setIsPlaying] = useState(false);
  const [playbackRate, setPlaybackRate] = useState(1);
  const [loopTrim, setLoopTrim] = useState(true);

  const [trimStartMs, setTrimStartMs] = useState(0);
  const [trimEndMs, setTrimEndMs] = useState(initialDurationMs);
  const [segments, setSegments] = useState<TimelineSegment[]>([
    { id: "seg-0", startMs: 0, endMs: initialDurationMs, kept: true },
  ]);

  const [storyboardFailed, setStoryboardFailed] = useState(false);
  const [isolatedFailed, setIsolatedFailed] = useState(false);

  const [outputTitle, setOutputTitle] = useState(`${clip.title} (Edited)`);
  const [applyNoiseGate, setApplyNoiseGate] = useState(
    settings?.micNoiseGateEnabled ?? false,
  );
  const [noiseGateThresholdDb, setNoiseGateThresholdDb] = useState(
    settings?.micNoiseGateThresholdDb ?? -42,
  );
  const [exporting, setExporting] = useState(false);
  const [exportedClip, setExportedClip] = useState<ClipRecord | null>(null);
  const [editorError, setEditorError] = useState<string | null>(null);

  const videoUrl = useMemo(
    () => buildClipVideoUrl(runtime, clip.id),
    [runtime, clip.id],
  );
  const storyboardUrl = useMemo(
    () => buildClipStoryboardUrl(runtime, clip.id),
    [runtime, clip.id],
  );

  const allTracks = useMemo(
    () => parseAudioTracks(clip.audioTracksJson),
    [clip.audioTracksJson],
  );
  const isolatedTracks = useMemo(
    () => allTracks.filter((t) => !/mixed/i.test(t.name)),
    [allTracks],
  );

  const [mixState, setMixState] = useState<Record<number, TrackMixState>>(() => {
    const init: Record<number, TrackMixState> = {};
    for (const t of isolatedTracks) {
      init[t.trackId] = { gainPct: 100, muted: false, solo: false };
    }
    return init;
  });

  const useIsolatedAudio =
    Boolean(runtime?.mediaBaseUrl) && isolatedTracks.length > 0 && !isolatedFailed;

  const anySolo = useMemo(
    () => isolatedTracks.some((t) => mixState[t.trackId]?.solo),
    [isolatedTracks, mixState],
  );

  // Load persisted tags on mount.
  useEffect(() => {
    let active = true;
    void client
      .getClipTags(clip.id)
      .then((tags) => {
        if (active) setTagsInput(tags.join(", "));
      })
      .catch(() => {});
    return () => {
      active = false;
    };
  }, [client, clip.id]);

  // Dispose Web Audio graph on unmount.
  useEffect(() => {
    return () => {
      const ctx = audioCtxRef.current;
      audioCtxRef.current = null;
      wiredNodesRef.current.clear();
      if (ctx) {
        void ctx.close().catch(() => {});
      }
    };
  }, []);

  const ensureAudioGraph = useCallback(() => {
    if (!useIsolatedAudio) return null;
    if (!audioCtxRef.current) {
      const AudioCtor =
        window.AudioContext ||
        (window as unknown as { webkitAudioContext: typeof AudioContext })
          .webkitAudioContext;
      if (!AudioCtor) return null;
      audioCtxRef.current = new AudioCtor();
    }
    const ctx = audioCtxRef.current;
    for (const track of isolatedTracks) {
      const el = trackRefs.current.get(track.trackId);
      if (!el) continue;
      if (!wiredNodesRef.current.has(track.trackId)) {
        try {
          const source = ctx.createMediaElementSource(el);
          const gain = ctx.createGain();
          source.connect(gain);
          gain.connect(ctx.destination);
          wiredNodesRef.current.set(track.trackId, { el, gain });
        } catch {
          // Element may already be wired or blocked; fall back gracefully.
          setIsolatedFailed(true);
          return null;
        }
      }
    }
    return ctx;
  }, [isolatedTracks, useIsolatedAudio]);

  // Apply mixer gains/mutes live to Web Audio GainNodes.
  useEffect(() => {
    const ctx = audioCtxRef.current;
    for (const track of isolatedTracks) {
      const st = mixState[track.trackId] ?? { gainPct: 100, muted: false, solo: false };
      const isMuted = st.muted || (anySolo && !st.solo);
      const gainVal = isMuted ? 0 : Math.max(0, Math.min(2, st.gainPct / 100));
      const wired = wiredNodesRef.current.get(track.trackId);
      if (wired && ctx) {
        wired.gain.gain.setTargetAtTime(gainVal, ctx.currentTime, 0.015);
      }
      const el = trackRefs.current.get(track.trackId);
      if (el) {
        // When not yet routed through Web Audio, approximate using element volume/muted.
        if (!wired) {
          el.muted = isMuted;
          el.volume = Math.min(1, gainVal);
        } else {
          el.muted = false;
          el.volume = 1;
        }
      }
    }
  }, [anySolo, isolatedTracks, mixState]);

  // Compute kept regions intersected with [trimStartMs, trimEndMs].
  const effectiveKeptSegments = useMemo(() => {
    const result: Array<{ startMs: number; endMs: number }> = [];
    for (const seg of segments) {
      if (!seg.kept) continue;
      const s = Math.max(trimStartMs, seg.startMs);
      const e = Math.min(trimEndMs, seg.endMs);
      if (e - s >= 50) {
        result.push({ startMs: Math.round(s), endMs: Math.round(e) });
      }
    }
    result.sort((a, b) => a.startMs - b.startMs);
    return result;
  }, [segments, trimEndMs, trimStartMs]);

  const keptDurationMs = useMemo(
    () => effectiveKeptSegments.reduce((sum, s) => sum + (s.endMs - s.startMs), 0),
    [effectiveKeptSegments],
  );

  const syncAudioElements = useCallback(
    (timeSec: number, play: boolean, rate: number) => {
      if (!useIsolatedAudio) return;
      for (const track of isolatedTracks) {
        const el = trackRefs.current.get(track.trackId);
        if (!el) continue;
        el.playbackRate = rate;
        if (Math.abs(el.currentTime - timeSec) > 0.08) {
          try {
            el.currentTime = timeSec;
          } catch {
            // Ignore seek before metadata ready.
          }
        }
        if (play) {
          void el.play().catch(() => {});
        } else {
          el.pause();
        }
      }
    },
    [isolatedTracks, useIsolatedAudio],
  );

  const seekToMs = useCallback(
    (targetMs: number) => {
      const clamped = Math.max(0, Math.min(durationMs, targetMs));
      const timeSec = clamped / 1000;
      const video = videoRef.current;
      if (video) {
        video.currentTime = timeSec;
      }
      setCurrentTimeMs(clamped);
      if (useIsolatedAudio) {
        for (const track of isolatedTracks) {
          const el = trackRefs.current.get(track.trackId);
          if (!el) continue;
          try {
            el.currentTime = timeSec;
          } catch {
            // Ignore seek before ready.
          }
        }
      }
    },
    [durationMs, isolatedTracks, useIsolatedAudio],
  );

  const togglePlayPause = useCallback(() => {
    const video = videoRef.current;
    if (!video) return;

    if (video.paused) {
      const ctx = ensureAudioGraph();
      if (ctx && ctx.state === "suspended") {
        void ctx.resume().catch(() => {});
      }
      // If playhead is outside kept regions, jump to start of first kept region.
      if (effectiveKeptSegments.length > 0) {
        const curMs = video.currentTime * 1000;
        const insideKept = effectiveKeptSegments.some(
          (s) => curMs >= s.startMs - 40 && curMs < s.endMs - 40,
        );
        if (!insideKept) {
          video.currentTime = effectiveKeptSegments[0].startMs / 1000;
        }
      }
      video.playbackRate = playbackRate;
      void video
        .play()
        .then(() => {
          syncAudioElements(video.currentTime, true, playbackRate);
        })
        .catch(() => {});
    } else {
      video.pause();
      syncAudioElements(video.currentTime, false, playbackRate);
    }
  }, [effectiveKeptSegments, ensureAudioGraph, playbackRate, syncAudioElements]);

  // Smooth rAF loop for playhead, drift correction, and skipping cut segments.
  useEffect(() => {
    let rafId = 0;
    const tick = () => {
      const video = videoRef.current;
      if (video && !video.paused) {
        const curMs = video.currentTime * 1000;
        let jumped = false;

        if (effectiveKeptSegments.length > 0) {
          const inSeg = effectiveKeptSegments.find(
            (s) => curMs >= s.startMs - 30 && curMs <= s.endMs,
          );
          if (!inSeg) {
            const nextSeg = effectiveKeptSegments.find((s) => s.startMs > curMs);
            if (nextSeg) {
              video.currentTime = nextSeg.startMs / 1000;
              jumped = true;
            } else if (loopTrim) {
              video.currentTime = effectiveKeptSegments[0].startMs / 1000;
              jumped = true;
            } else {
              video.pause();
              syncAudioElements(video.currentTime, false, playbackRate);
            }
          }
        }

        const updatedSec = video.currentTime;
        setCurrentTimeMs(updatedSec * 1000);

        if (useIsolatedAudio) {
          for (const track of isolatedTracks) {
            const el = trackRefs.current.get(track.trackId);
            if (!el) continue;
            if (jumped || Math.abs(el.currentTime - updatedSec) > 0.12) {
              try {
                el.currentTime = updatedSec;
              } catch {
                // Ignore before metadata ready.
              }
            }
          }
        }
      }
      rafId = window.requestAnimationFrame(tick);
    };
    rafId = window.requestAnimationFrame(tick);
    return () => window.cancelAnimationFrame(rafId);
  }, [effectiveKeptSegments, isolatedTracks, loopTrim, playbackRate, syncAudioElements, useIsolatedAudio]);

  // Keyboard shortcuts: Space, ArrowLeft (-1s), ArrowRight (+1s).
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (isEditableElement(e.target)) return;
      if (e.code === "Space") {
        e.preventDefault();
        togglePlayPause();
      } else if (e.code === "ArrowLeft") {
        e.preventDefault();
        seekToMs(currentTimeMs - 1000);
      } else if (e.code === "ArrowRight") {
        e.preventDefault();
        seekToMs(currentTimeMs + 1000);
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [currentTimeMs, seekToMs, togglePlayPause]);

  const handleVideoLoadedMetadata = () => {
    const video = videoRef.current;
    if (!video || !Number.isFinite(video.duration) || video.duration <= 0) return;
    const realMs = Math.round(video.duration * 1000);
    if (Math.abs(realMs - durationMs) > 250) {
      setDurationMs(realMs);
      setTrimEndMs((prev) =>
        Math.abs(prev - durationMs) < 100 ? realMs : Math.min(prev, realMs),
      );
      setSegments((prev) => {
        if (prev.length === 1 && prev[0].startMs === 0) {
          return [{ ...prev[0], endMs: realMs }];
        }
        return prev.map((s) => ({
          ...s,
          startMs: Math.min(s.startMs, realMs),
          endMs: Math.min(s.endMs, realMs),
        }));
      });
    }
  };

  const handleSpeedChange = (nextRate: number) => {
    setPlaybackRate(nextRate);
    if (videoRef.current) {
      videoRef.current.playbackRate = nextRate;
    }
    if (useIsolatedAudio) {
      for (const track of isolatedTracks) {
        const el = trackRefs.current.get(track.trackId);
        if (el) el.playbackRate = nextRate;
      }
    }
  };

  const handleFullscreen = () => {
    const shell = playerShellRef.current;
    if (!shell) return;
    if (document.fullscreenElement) {
      void document.exitFullscreen().catch(() => {});
    } else {
      void shell.requestFullscreen?.().catch(() => {});
    }
  };

  // Timeline pointer drag handling.
  const msFromPointerX = useCallback(
    (clientX: number): number => {
      const el = timelineRef.current;
      if (!el) return 0;
      const rect = el.getBoundingClientRect();
      if (rect.width <= 0) return 0;
      const ratio = Math.max(0, Math.min(1, (clientX - rect.left) / rect.width));
      return ratio * durationMs;
    },
    [durationMs],
  );

  const applyDrag = useCallback(
    (clientX: number) => {
      const mode = dragModeRef.current;
      if (!mode) return;
      const ms = msFromPointerX(clientX);
      if (mode === "playhead") {
        seekToMs(ms);
      } else if (mode === "in") {
        const clamped = Math.max(0, Math.min(trimEndMs - 200, ms));
        setTrimStartMs(clamped);
        seekToMs(clamped);
      } else if (mode === "out") {
        const clamped = Math.min(durationMs, Math.max(trimStartMs + 200, ms));
        setTrimEndMs(clamped);
        seekToMs(clamped);
      }
    },
    [durationMs, msFromPointerX, seekToMs, trimEndMs, trimStartMs],
  );

  useEffect(() => {
    const onMove = (e: PointerEvent) => {
      if (!dragModeRef.current) return;
      if (Math.abs(e.clientX - dragStartXRef.current) > 4) {
        dragMovedRef.current = true;
      }
      applyDrag(e.clientX);
    };
    const onUp = () => {
      dragModeRef.current = null;
    };
    window.addEventListener("pointermove", onMove);
    window.addEventListener("pointerup", onUp);
    return () => {
      window.removeEventListener("pointermove", onMove);
      window.removeEventListener("pointerup", onUp);
    };
  }, [applyDrag]);

  const startDrag = (
    e: ReactPointerEvent,
    mode: "playhead" | "in" | "out",
  ) => {
    e.stopPropagation();
    e.preventDefault();
    dragModeRef.current = mode;
    dragStartXRef.current = e.clientX;
    dragMovedRef.current = false;
    applyDrag(e.clientX);
  };

  const handleSplitAtPlayhead = () => {
    const ms = currentTimeMs;
    setSegments((prev) => {
      const idx = prev.findIndex((s) => ms > s.startMs + 150 && ms < s.endMs - 150);
      if (idx === -1) {
        onNotify("Move the playhead inside a segment (away from edges) to split", true);
        return prev;
      }
      const target = prev[idx];
      const left: TimelineSegment = {
        ...target,
        endMs: Math.round(ms),
      };
      const right: TimelineSegment = {
        id: `seg-${nextSegIdRef.current++}`,
        startMs: Math.round(ms),
        endMs: target.endMs,
        kept: target.kept,
      };
      return [...prev.slice(0, idx), left, right, ...prev.slice(idx + 1)];
    });
  };

  const handleToggleSegment = (segId: string) => {
    setSegments((prev) => {
      const target = prev.find((s) => s.id === segId);
      if (!target) return prev;
      const next = prev.map((s) =>
        s.id === segId ? { ...s, kept: !s.kept } : s,
      );
      if (!next.some((s) => s.kept)) {
        onNotify("At least one segment must remain kept for export", true);
        return prev;
      }
      return next;
    });
  };

  const handleResetTrim = () => {
    setTrimStartMs(0);
    setTrimEndMs(durationMs);
    setSegments([{ id: `seg-${nextSegIdRef.current++}`, startMs: 0, endMs: durationMs, kept: true }]);
    seekToMs(0);
  };

  const handleSaveMetadata = async () => {
    if (!runtime) return;
    setSavingMeta(true);
    setEditorError(null);
    try {
      const parsedTags = tagsInput
        .split(",")
        .map((t) => t.trim())
        .filter(Boolean);
      const res = await client.updateClip({
        id: clip.id,
        title: title.trim() || clip.title,
        gameId: gameId || null,
        tags: parsedTags,
      });
      setTitle(res.clip.title);
      setGameId(res.clip.gameId ?? "");
      setTagsInput(res.tags.join(", "));
      onClipUpdated(res.clip);
      onNotify("Saved clip details and tags");
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      setEditorError(msg);
      onNotify(`Failed to save metadata: ${msg}`, true);
    } finally {
      setSavingMeta(false);
    }
  };

  const handleExportCopy = async () => {
    if (!runtime) return;
    if (effectiveKeptSegments.length === 0) {
      setEditorError("Keep at least one trimmed segment before exporting.");
      return;
    }
    setExporting(true);
    setEditorError(null);
    setExportedClip(null);
    try {
      const audioEdits: AudioTrackEdit[] = isolatedTracks.map((t) => {
        const st = mixState[t.trackId] ?? { gainPct: 100, muted: false, solo: false };
        const isMuted = st.muted || (anySolo && !st.solo);
        return {
          trackId: t.trackId,
          gainPct: Math.round(st.gainPct),
          muted: isMuted,
        };
      });

      const startMs = BigInt(effectiveKeptSegments[0].startMs);
      const endMs = BigInt(
        effectiveKeptSegments[effectiveKeptSegments.length - 1].endMs,
      );

      const created = await client.trimClip({
        id: clip.id,
        startMs,
        endMs,
        segments: effectiveKeptSegments.map((s) => ({
          startMs: BigInt(s.startMs),
          endMs: BigInt(s.endMs),
        })),
        title: outputTitle.trim() || `${clip.title} (Edited)`,
        audioEdits: audioEdits.length > 0 ? audioEdits : null,
        applyMicNoiseGate: applyNoiseGate,
        micNoiseGateThresholdDb: noiseGateThresholdDb,
      });

      setExportedClip(created);
      onClipCreated(created);
      onNotify(`Saved edited copy "${created.title}" (original clip kept untouched)`);
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      setEditorError(msg);
      onNotify(`Export failed: ${msg}`, true);
    } finally {
      setExporting(false);
    }
  };

  const gameOptions = useMemo(() => {
    const opts = [...games];
    if (clip.gameId && !opts.some((g) => g.id === clip.gameId)) {
      opts.unshift({
        id: clip.gameId,
        name: clip.gameId,
        clipCount: 1,
        overrides: {
          preRollSec: null,
          postRollSec: null,
          captureMode: null,
          autoRecord: null,
        },
      });
    }
    return opts;
  }, [clip.gameId, games]);

  const timeTicks = useMemo(() => {
    const count = 6;
    const ticks: Array<{ pct: number; label: string }> = [];
    for (let i = 0; i <= count; i++) {
      const pct = (i / count) * 100;
      ticks.push({ pct, label: formatClockMs((durationMs * i) / count) });
    }
    return ticks;
  }, [durationMs]);

  const inPct = (trimStartMs / durationMs) * 100;
  const outPct = (trimEndMs / durationMs) * 100;
  const playheadPct = Math.max(0, Math.min(100, (currentTimeMs / durationMs) * 100));

  return (
    <section className="editor-container">
      <header className="editor-header">
        <div className="editor-header-left">
          <button className="btn-secondary btn-sm" onClick={onBack}>
            ← Back to Hub
          </button>
          <input
            type="text"
            className="editor-title-input"
            value={title}
            aria-label="Clip title"
            onChange={(e) => setTitle(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter") void handleSaveMetadata();
            }}
          />
          <select
            className="editor-game-select"
            value={gameId}
            aria-label="Clip game"
            onChange={(e) => setGameId(e.target.value)}
          >
            <option value="">Uncategorized</option>
            {gameOptions.map((g) => (
              <option key={g.id} value={g.id}>
                {g.name}
              </option>
            ))}
          </select>
        </div>

        <div className="editor-header-right">
          <button
            className="btn-sm"
            onClick={() => void handleSaveMetadata()}
            disabled={!runtime || savingMeta}
          >
            {savingMeta ? "Saving..." : "Save"}
          </button>
          <button className="btn-secondary btn-sm" onClick={onOpenFolder}>
            Open Folder
          </button>
          <button
            className="btn-secondary btn-sm"
            disabled
            title="Share links and Discord upload arrive in Phase 5"
          >
            Share (Phase 5)
          </button>
        </div>
      </header>

      <div className="editor-tags-row">
        <label className="editor-tags-label">
          <span>Tags</span>
          <input
            type="text"
            className="editor-tags-input"
            placeholder="clutch, overtime, aerial (comma-separated)"
            value={tagsInput}
            onChange={(e) => setTagsInput(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter") void handleSaveMetadata();
            }}
          />
        </label>
        <span className="editor-meta-hint">
          {clip.width > 0 && clip.height > 0
            ? `${clip.width}×${clip.height} · ${Math.round(clip.fps)}fps`
            : `${Math.round(clip.fps)}fps`}{" "}
          · {clip.codec.toUpperCase()}
        </span>
      </div>

      {/* Hidden isolated audio elements driven through Web Audio API */}
      {useIsolatedAudio &&
        isolatedTracks.map((track) => {
          const trackUrl = buildClipTrackUrl(runtime, clip.id, track.trackId);
          if (!trackUrl) return null;
          return (
            <audio
              key={`${clip.id}-track-${track.trackId}`}
              ref={(el) => {
                if (el) {
                  trackRefs.current.set(track.trackId, el);
                } else {
                  trackRefs.current.delete(track.trackId);
                }
              }}
              src={trackUrl}
              crossOrigin="anonymous"
              preload="auto"
              onError={() => {
                setIsolatedFailed(true);
              }}
            />
          );
        })}

      <div className="editor-player-shell" ref={playerShellRef}>
        <div
          className="editor-video-stage"
          onClick={togglePlayPause}
        >
          {videoUrl ? (
            <video
              ref={videoRef}
              className="editor-video"
              src={videoUrl}
              crossOrigin="anonymous"
              playsInline
              muted={useIsolatedAudio}
              onLoadedMetadata={handleVideoLoadedMetadata}
              onPlay={() => {
                setIsPlaying(true);
                const video = videoRef.current;
                if (video) {
                  syncAudioElements(video.currentTime, true, playbackRate);
                }
              }}
              onPause={() => {
                setIsPlaying(false);
                const video = videoRef.current;
                if (video) {
                  syncAudioElements(video.currentTime, false, playbackRate);
                }
              }}
              onEnded={() => {
                setIsPlaying(false);
                const video = videoRef.current;
                if (video) {
                  syncAudioElements(video.currentTime, false, playbackRate);
                }
              }}
            />
          ) : (
            <div className="editor-video-empty">
              Daemon media server unavailable. Reconnect to preview this clip.
            </div>
          )}
        </div>

        <div className="transport-bar">
          <div className="transport-left">
            <button
              className="transport-btn transport-btn-play"
              onClick={togglePlayPause}
              title="Play / Pause (Space)"
            >
              {isPlaying ? "Pause" : "Play"}
            </button>
            <button
              className="transport-btn"
              onClick={() => seekToMs(currentTimeMs - 1000)}
              title="Back 1 second (←)"
            >
              -1s
            </button>
            <button
              className="transport-btn"
              onClick={() => seekToMs(currentTimeMs + 1000)}
              title="Forward 1 second (→)"
            >
              +1s
            </button>
            <span className="transport-time">
              {formatClockMs(currentTimeMs)} / {formatClockMs(durationMs)}
              <span className="transport-kept">
                {" "}
                (kept {formatClockMs(keptDurationMs)})
              </span>
            </span>
          </div>

          <div className="transport-right">
            <select
              className="transport-select"
              value={playbackRate}
              aria-label="Playback speed"
              onChange={(e) => handleSpeedChange(Number(e.target.value))}
            >
              {SPEED_OPTIONS.map((spd) => (
                <option key={spd} value={spd}>
                  {spd}x
                </option>
              ))}
            </select>
            <button
              className={`transport-btn ${loopTrim ? "active" : ""}`}
              onClick={() => setLoopTrim((v) => !v)}
              title="Loop playback within kept trim regions"
            >
              Loop Trim
            </button>
            <button
              className="transport-btn"
              onClick={handleFullscreen}
              title="Toggle fullscreen"
            >
              Fullscreen
            </button>
          </div>
        </div>
      </div>

      {/* Storyboard Timeline */}
      <div className="editor-card">
        <div className="timeline-toolbar">
          <div className="timeline-toolbar-left">
            <h2>Timeline &amp; Trim</h2>
            <span className="timeline-summary">
              Kept: {formatClockMs(keptDurationMs)} / {formatClockMs(durationMs)} ·{" "}
              {effectiveKeptSegments.length} kept segment(s)
            </span>
          </div>
          <div className="timeline-toolbar-actions">
            <button
              className="btn-secondary btn-xs"
              onClick={() =>
                setTrimStartMs(Math.max(0, Math.min(trimEndMs - 200, currentTimeMs)))
              }
            >
              Set In
            </button>
            <button
              className="btn-secondary btn-xs"
              onClick={() =>
                setTrimEndMs(
                  Math.min(durationMs, Math.max(trimStartMs + 200, currentTimeMs)),
                )
              }
            >
              Set Out
            </button>
            <button className="btn-secondary btn-xs" onClick={handleSplitAtPlayhead}>
              Split at Playhead
            </button>
            <button className="btn-secondary btn-xs" onClick={handleResetTrim}>
              Reset Trim
            </button>
          </div>
        </div>

        <div
          className="timeline-ruler"
          onPointerDown={(e) => startDrag(e, "playhead")}
          title="Click or drag ruler to scrub playhead"
        >
          {timeTicks.map((t) => (
            <span
              key={t.pct}
              className="timeline-tick"
              style={{ left: `${t.pct}%` }}
            >
              {t.label}
            </span>
          ))}
        </div>

        <div
          ref={timelineRef}
          className="timeline-track"
          onPointerDown={(e) => startDrag(e, "playhead")}
        >
          {storyboardUrl && !storyboardFailed ? (
            <img
              src={storyboardUrl}
              alt="Clip storyboard filmstrip"
              className="timeline-storyboard-img"
              draggable={false}
              onError={() => setStoryboardFailed(true)}
            />
          ) : (
            <div className="timeline-storyboard-fallback" />
          )}

          {/* Segments overlay: click to toggle Keep / Cut */}
          <div className="timeline-segments-layer">
            {segments.map((seg) => {
              const leftPct = (seg.startMs / durationMs) * 100;
              const widthPct = ((seg.endMs - seg.startMs) / durationMs) * 100;
              return (
                <div
                  key={seg.id}
                  className={`timeline-segment ${seg.kept ? "kept" : "cut"}`}
                  style={{ left: `${leftPct}%`, width: `${widthPct}%` }}
                  title={
                    seg.kept
                      ? "Click to cut this segment out on export (drag to scrub)"
                      : "Cut segment — click to restore (drag to scrub)"
                  }
                  onPointerUp={() => {
                    if (segments.length > 1 && !dragMovedRef.current) {
                      handleToggleSegment(seg.id);
                    }
                  }}
                >
                  {segments.length > 1 && (
                    <button
                      type="button"
                      className={`segment-badge ${seg.kept ? "keep" : "cut"}`}
                      onPointerDown={(e) => {
                        e.stopPropagation();
                      }}
                      onClick={(e) => {
                        e.stopPropagation();
                        handleToggleSegment(seg.id);
                      }}
                    >
                      {seg.kept ? "KEEP" : "CUT"}
                    </button>
                  )}
                </div>
              );
            })}
          </div>

          {/* Outer trimmed-off masks */}
          <div
            className="timeline-trim-mask"
            style={{ left: 0, width: `${inPct}%` }}
          />
          <div
            className="timeline-trim-mask"
            style={{ left: `${outPct}%`, width: `${Math.max(0, 100 - outPct)}%` }}
          />

          {/* Trim In / Out handles */}
          <div
            className="timeline-handle timeline-handle-in"
            style={{ left: `${inPct}%` }}
            title={`Trim In: ${formatClockMs(trimStartMs)}`}
            onPointerDown={(e) => startDrag(e, "in")}
          />
          <div
            className="timeline-handle timeline-handle-out"
            style={{ left: `${outPct}%` }}
            title={`Trim Out: ${formatClockMs(trimEndMs)}`}
            onPointerDown={(e) => startDrag(e, "out")}
          />

          {/* Playhead */}
          <div
            className="timeline-playhead"
            style={{ left: `${playheadPct}%` }}
          />
        </div>
        <p className="timeline-hint">
          Drag blue handles to trim start/end. Use <strong>Split at Playhead</strong> to
          slice out dead air, then click any segment to toggle Keep / Cut.
        </p>
      </div>

      {/* Bottom Split: Audio Mixer + Non-Destructive Export */}
      <div className="editor-bottom-grid">
        <div className="editor-card">
          <div className="card-header">
            <h2>Audio Mixer</h2>
            <span className="badge">
              {useIsolatedAudio
                ? "Live Multi-Track"
                : isolatedTracks.length > 0 && isolatedFailed
                  ? "Mixed Fallback"
                  : "Single Track"}
            </span>
          </div>

          {isolatedTracks.length > 0 ? (
            <div className="mixer-tracks">
              {isolatedFailed && (
                <p className="mixer-note">
                  Isolated track streams failed to load in preview — playing mixed audio
                  directly from video. Slider edits still apply on export.
                </p>
              )}
              {isolatedTracks.map((track) => {
                const st = mixState[track.trackId] ?? {
                  gainPct: 100,
                  muted: false,
                  solo: false,
                };
                const effectiveMuted = st.muted || (anySolo && !st.solo);
                return (
                  <div key={track.trackId} className="mixer-row">
                    <div className="mixer-row-head">
                      <span className="mixer-track-name">
                        {track.name}
                        {track.channels ? ` (${track.channels}ch)` : ""}
                      </span>
                      <div className="mixer-buttons">
                        <button
                          className={`btn-xs ${st.muted ? "btn-danger" : "btn-secondary"}`}
                          onClick={() =>
                            setMixState((prev) => ({
                              ...prev,
                              [track.trackId]: { ...st, muted: !st.muted },
                            }))
                          }
                        >
                          Mute
                        </button>
                        <button
                          className={`btn-xs ${st.solo ? "btn-solo-active" : "btn-secondary"}`}
                          onClick={() =>
                            setMixState((prev) => ({
                              ...prev,
                              [track.trackId]: { ...st, solo: !st.solo },
                            }))
                          }
                        >
                          Solo
                        </button>
                        <span className="slider-value mixer-pct">
                          {effectiveMuted ? "Muted" : `${st.gainPct}%`}
                        </span>
                      </div>
                    </div>
                    <input
                      type="range"
                      min={0}
                      max={200}
                      step={5}
                      value={st.gainPct}
                      onChange={(e) => {
                        const val = Number(e.target.value);
                        setMixState((prev) => ({
                          ...prev,
                          [track.trackId]: { ...st, gainPct: val },
                        }));
                      }}
                    />
                  </div>
                );
              })}
            </div>
          ) : (
            <p className="muted">
              This clip only has a combined audio track (or no separate game/mic metadata).
              New recordings automatically capture separate Game and Mic tracks.
            </p>
          )}

          <div className="mixer-noise-gate">
            <label className="toggle-row toggle-row-inline">
              <input
                type="checkbox"
                checked={applyNoiseGate}
                onChange={(e) => setApplyNoiseGate(e.target.checked)}
              />
              <div>
                <span className="toggle-title">Apply Mic Noise Gate on export</span>
                <span className="toggle-hint">
                  Attenuates keyboard clatter and background hum when you aren&apos;t speaking.
                </span>
              </div>
            </label>
            <div className="slider-field" style={{ marginTop: 10 }}>
              <div className="slider-header">
                <span>Noise Gate Threshold</span>
                <span className="slider-value">{noiseGateThresholdDb} dB</span>
              </div>
              <input
                type="range"
                min={-60}
                max={-20}
                step={1}
                disabled={!applyNoiseGate}
                value={noiseGateThresholdDb}
                onChange={(e) => setNoiseGateThresholdDb(Number(e.target.value))}
              />
            </div>
          </div>
        </div>

        <div className="editor-card">
          <div className="card-header">
            <h2>Non-Destructive Export</h2>
            <span className="badge badge-detecting">Original Kept</span>
          </div>
          <p className="muted">
            Saves a brand-new edited copy with your trim window, cut segments, audio mix,
            and optional noise gate. Your original recording is never overwritten.
          </p>

          <label className="field field-full">
            <span>Output Title</span>
            <input
              type="text"
              className="field-text-wide"
              value={outputTitle}
              onChange={(e) => setOutputTitle(e.target.value)}
            />
          </label>

          <div className="export-actions">
            <button
              className="btn-success"
              onClick={() => void handleExportCopy()}
              disabled={!runtime || exporting || effectiveKeptSegments.length === 0}
            >
              {exporting ? "Exporting Edited Copy..." : "Save Edited Copy"}
            </button>
          </div>

          {exporting && (
            <div className="export-progress">
              <div className="export-progress-bar" />
            </div>
          )}

          {exportedClip && (
            <div className="banner banner-info" style={{ marginTop: 12 }}>
              <div className="banner-copy">
                <strong>Saved &ldquo;{exportedClip.title}&rdquo;</strong>
                <span>Original clip kept untouched.</span>
              </div>
              <button
                className="btn-xs"
                onClick={() => onOpenClip(exportedClip)}
              >
                Open Copy
              </button>
            </div>
          )}

          {editorError && <p className="error">{editorError}</p>}
        </div>
      </div>
    </section>
  );
}
