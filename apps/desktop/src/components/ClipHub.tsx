import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  buildClipThumbUrl,
  buildClipVideoUrl,
  type PrisIpcClient,
} from "../ipc/client";
import type { ClipRecord } from "../ipc/generated/ClipRecord";
import type { DaemonRuntimeInfo } from "../ipc/generated/DaemonRuntimeInfo";
import type { GameSummary } from "../ipc/generated/GameSummary";

interface ClipHubProps {
  client: PrisIpcClient;
  runtime: DaemonRuntimeInfo | null;
  games: GameSummary[];
  refreshToken: number;
  hotkeyLabel: string;
  onOpenClip: (clip: ClipRecord) => void;
  onOpenFolder: () => void;
  onGamesChanged: () => void;
  onNotify: (message: string, isError?: boolean) => void;
}

type SortOption = "newest" | "oldest" | "game" | "duration" | "size";
type ViewMode = "grid" | "list";

function formatDurationBadge(value: number | bigint): string {
  const totalSec = Math.max(0, Math.round(Number(value) / 1000));
  const mins = Math.floor(totalSec / 60);
  const secs = totalSec % 60;
  return `${mins}:${secs.toString().padStart(2, "0")}`;
}

function formatBytes(value: number | bigint): string {
  const bytes = Math.max(0, Number(value));
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  if (bytes < 1024 * 1024 * 1024) {
    return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
  }
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}

function formatResolutionBadge(clip: ClipRecord): string {
  const fps = Math.round(clip.fps || 0);
  if (clip.height > 0 && fps > 0) {
    return `${clip.height}p${fps}`;
  }
  if (clip.height > 0) {
    return `${clip.height}p`;
  }
  return fps > 0 ? `${fps}fps` : clip.codec.toUpperCase();
}

function formatDateHeading(iso: string): string {
  const parsed = new Date(iso);
  if (Number.isNaN(parsed.getTime())) return "Earlier";

  const now = new Date();
  const todayStart = new Date(now.getFullYear(), now.getMonth(), now.getDate()).getTime();
  const itemStart = new Date(
    parsed.getFullYear(),
    parsed.getMonth(),
    parsed.getDate(),
  ).getTime();
  const dayDiff = Math.round((todayStart - itemStart) / 86_400_000);

  if (dayDiff === 0) return "Today";
  if (dayDiff === 1) return "Yesterday";
  return parsed.toLocaleDateString(undefined, {
    weekday: "short",
    month: "short",
    day: "numeric",
    year: parsed.getFullYear() === now.getFullYear() ? undefined : "numeric",
  });
}

function formatTimestampShort(iso: string): string {
  const parsed = new Date(iso);
  if (Number.isNaN(parsed.getTime())) return "";
  return parsed.toLocaleTimeString(undefined, {
    hour: "numeric",
    minute: "2-digit",
  });
}

interface ClipCardProps {
  clip: ClipRecord;
  gameLabel: string;
  runtime: DaemonRuntimeInfo | null;
  viewMode: ViewMode;
  inTrash: boolean;
  onOpen: (clip: ClipRecord) => void;
  onRename: (clip: ClipRecord, newTitle: string) => Promise<void>;
  onDelete: (clip: ClipRecord, permanent: boolean) => Promise<void>;
  onRestore: (clip: ClipRecord) => Promise<void>;
}

function ClipCard({
  clip,
  gameLabel,
  runtime,
  viewMode,
  inTrash,
  onOpen,
  onRename,
  onDelete,
  onRestore,
}: ClipCardProps) {
  const [thumbFailed, setThumbFailed] = useState(false);
  const [showPreview, setShowPreview] = useState(false);
  const [editing, setEditing] = useState(false);
  const [draftTitle, setDraftTitle] = useState(clip.title);
  const [confirmPermanent, setConfirmPermanent] = useState(false);
  const [busy, setBusy] = useState(false);
  const hoverTimerRef = useRef<number | null>(null);
  const inputRef = useRef<HTMLInputElement | null>(null);

  const thumbUrl = useMemo(
    () => buildClipThumbUrl(runtime, clip.id),
    [runtime, clip.id],
  );
  const videoUrl = useMemo(
    () => buildClipVideoUrl(runtime, clip.id),
    [runtime, clip.id],
  );

  useEffect(() => {
    setThumbFailed(false);
  }, [thumbUrl]);

  useEffect(() => {
    setDraftTitle(clip.title);
  }, [clip.title]);

  useEffect(() => {
    if (editing) {
      inputRef.current?.focus();
      inputRef.current?.select();
    }
  }, [editing]);

  useEffect(() => {
    return () => {
      if (hoverTimerRef.current !== null) {
        window.clearTimeout(hoverTimerRef.current);
      }
    };
  }, []);

  const handleMouseEnter = () => {
    if (editing || !videoUrl || inTrash) return;
    if (hoverTimerRef.current !== null) {
      window.clearTimeout(hoverTimerRef.current);
    }
    hoverTimerRef.current = window.setTimeout(() => {
      hoverTimerRef.current = null;
      setShowPreview(true);
    }, 250);
  };

  const handleMouseLeave = () => {
    if (hoverTimerRef.current !== null) {
      window.clearTimeout(hoverTimerRef.current);
      hoverTimerRef.current = null;
    }
    setShowPreview(false);
    setConfirmPermanent(false);
  };

  const commitRename = async () => {
    const trimmed = draftTitle.trim();
    if (!trimmed || trimmed === clip.title) {
      setDraftTitle(clip.title);
      setEditing(false);
      return;
    }
    setBusy(true);
    try {
      await onRename(clip, trimmed);
      setEditing(false);
    } finally {
      setBusy(false);
    }
  };

  const handleSoftOrPermanentDelete = async () => {
    if (inTrash) {
      if (!confirmPermanent) {
        setConfirmPermanent(true);
        return;
      }
      setBusy(true);
      try {
        await onDelete(clip, true);
      } finally {
        setBusy(false);
        setConfirmPermanent(false);
      }
      return;
    }
    setBusy(true);
    try {
      await onDelete(clip, false);
    } finally {
      setBusy(false);
    }
  };

  const handleRestore = async () => {
    setBusy(true);
    try {
      await onRestore(clip);
    } finally {
      setBusy(false);
    }
  };

  const resBadge = formatResolutionBadge(clip);
  const durBadge = formatDurationBadge(clip.durationMs);
  const sizeLabel = formatBytes(clip.sizeBytes);
  const timeLabel = formatTimestampShort(clip.createdAt);

  return (
    <article
      className={`clip-card ${viewMode === "list" ? "clip-card-list" : "clip-card-grid"} ${inTrash ? "clip-card-trash" : ""}`}
      onMouseEnter={handleMouseEnter}
      onMouseLeave={handleMouseLeave}
      onClick={() => {
        if (!editing) onOpen(clip);
      }}
      role="button"
      tabIndex={0}
      onKeyDown={(e) => {
        if (editing) return;
        if (e.key === "Enter" || e.key === " ") {
          e.preventDefault();
          onOpen(clip);
        }
      }}
    >
      <div className="clip-thumb-wrap">
        {thumbUrl && !thumbFailed ? (
          <img
            src={thumbUrl}
            alt={clip.title}
            className="clip-thumb-img"
            loading="lazy"
            onError={() => setThumbFailed(true)}
          />
        ) : (
          <div className="clip-thumb-placeholder" aria-hidden="true">
            <svg viewBox="0 0 24 24" className="clip-thumb-icon">
              <path
                fill="currentColor"
                d="M8 5.14v13.72a1 1 0 0 0 1.52.85l11-6.86a1 1 0 0 0 0-1.7l-11-6.86A1 1 0 0 0 8 5.14Z"
              />
            </svg>
            <span>{resBadge}</span>
          </div>
        )}

        {showPreview && videoUrl && (
          <video
            className="clip-preview-video"
            src={videoUrl}
            muted
            loop
            autoPlay
            playsInline
            preload="metadata"
          />
        )}

        <div className="clip-thumb-overlay-top">
          <span className="clip-pill clip-pill-game">{gameLabel}</span>
          {inTrash && <span className="clip-pill clip-pill-trash">Trash</span>}
        </div>
        <div className="clip-thumb-overlay-bottom">
          <span className="clip-pill clip-pill-dark">{resBadge}</span>
          <span className="clip-pill clip-pill-duration">{durBadge}</span>
        </div>
      </div>

      <div className="clip-card-body">
        {editing ? (
          <div
            className="clip-rename-row"
            onClick={(e) => e.stopPropagation()}
          >
            <input
              ref={inputRef}
              type="text"
              className="clip-rename-input"
              value={draftTitle}
              disabled={busy}
              onChange={(e) => setDraftTitle(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter") {
                  e.preventDefault();
                  void commitRename();
                } else if (e.key === "Escape") {
                  e.preventDefault();
                  setDraftTitle(clip.title);
                  setEditing(false);
                }
              }}
            />
            <button
              className="btn-xs"
              disabled={busy}
              onClick={() => void commitRename()}
            >
              Save
            </button>
            <button
              className="btn-xs btn-secondary"
              disabled={busy}
              onClick={() => {
                setDraftTitle(clip.title);
                setEditing(false);
              }}
            >
              Cancel
            </button>
          </div>
        ) : (
          <div className="clip-card-title-row">
            <h3 className="clip-card-title" title={clip.title}>
              {clip.title}
            </h3>
          </div>
        )}

        <div className="clip-card-meta">
          <span>{gameLabel}</span>
          <span>·</span>
          <span>{durBadge}</span>
          <span>·</span>
          <span>{resBadge}</span>
          <span>·</span>
          <span>{sizeLabel}</span>
          {timeLabel && (
            <>
              <span>·</span>
              <span>{timeLabel}</span>
            </>
          )}
        </div>

        <div
          className="clip-card-actions"
          onClick={(e) => e.stopPropagation()}
        >
          <button
            className="btn-xs btn-ghost"
            onClick={() => onOpen(clip)}
            disabled={busy}
          >
            Open
          </button>

          {!inTrash ? (
            <>
              <button
                className="btn-xs btn-ghost"
                onClick={() => setEditing(true)}
                disabled={busy}
              >
                Rename
              </button>
              <button
                className="btn-xs btn-ghost btn-ghost-danger"
                onClick={() => void handleSoftOrPermanentDelete()}
                disabled={busy}
              >
                Delete
              </button>
            </>
          ) : (
            <>
              <button
                className="btn-xs btn-ghost btn-ghost-success"
                onClick={() => void handleRestore()}
                disabled={busy}
              >
                Restore
              </button>
              <button
                className="btn-xs btn-ghost btn-ghost-danger"
                onClick={() => void handleSoftOrPermanentDelete()}
                disabled={busy}
              >
                {confirmPermanent ? "Confirm Delete" : "Delete Permanently"}
              </button>
            </>
          )}
        </div>
      </div>
    </article>
  );
}

export function ClipHub({
  client,
  runtime,
  games,
  refreshToken,
  hotkeyLabel,
  onOpenClip,
  onOpenFolder,
  onGamesChanged,
  onNotify,
}: ClipHubProps) {
  const [selectedGameId, setSelectedGameId] = useState<string | null>(null);
  const [showTrash, setShowTrash] = useState(false);
  const [searchInput, setSearchInput] = useState("");
  const [debouncedSearch, setDebouncedSearch] = useState("");
  const [sort, setSort] = useState<SortOption>("newest");
  const [viewMode, setViewMode] = useState<ViewMode>("grid");
  const [clips, setClips] = useState<ClipRecord[]>([]);
  const [totalActiveCount, setTotalActiveCount] = useState<number>(0);
  const [uncategorizedCount, setUncategorizedCount] = useState<number>(0);
  const [loading, setLoading] = useState(false);
  const [scanning, setScanning] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    const timer = window.setTimeout(() => {
      setDebouncedSearch(searchInput.trim());
    }, 220);
    return () => window.clearTimeout(timer);
  }, [searchInput]);

  const gameNameMap = useMemo(() => {
    const map = new Map<string, string>();
    for (const g of games) {
      map.set(g.id, g.name);
    }
    return map;
  }, [games]);

  const resolveGameName = useCallback(
    (gameId: string | null): string => {
      if (!gameId) return "Uncategorized";
      return gameNameMap.get(gameId) ?? gameId;
    },
    [gameNameMap],
  );

  const loadClips = useCallback(async () => {
    if (!runtime) {
      setClips([]);
      return;
    }
    setLoading(true);
    setError(null);
    try {
      const list = await client.listClips({
        limit: 200,
        offset: 0,
        gameId: showTrash ? null : selectedGameId,
        search: debouncedSearch || null,
        includeDeleted: showTrash,
        sort,
      });
      // When viewing Trash, show deleted clips only so Trash feels clean and predictable.
      const nextClips = showTrash ? list.filter((c) => Boolean(c.deletedAt)) : list;
      setClips(nextClips);
      if (!showTrash && selectedGameId === null && !debouncedSearch) {
        setTotalActiveCount(nextClips.length);
        setUncategorizedCount(nextClips.filter((c) => !c.gameId).length);
      }
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setLoading(false);
    }
  }, [client, debouncedSearch, runtime, selectedGameId, showTrash, sort]);

  useEffect(() => {
    void loadClips();
  }, [loadClips, refreshToken]);

  const handleScanFolder = async () => {
    if (!runtime) return;
    setScanning(true);
    try {
      const res = await client.importFolder();
      const pruned = res.pruned ?? 0;
      if (res.imported > 0 && pruned > 0) {
        onNotify(`Imported ${res.imported} new clip(s) and removed ${pruned} missing clip(s)`);
      } else if (res.imported > 0) {
        onNotify(`Imported ${res.imported} clip(s) from your Clips folder`);
      } else if (pruned > 0) {
        onNotify(`Removed ${pruned} missing clip(s) from Clip Hub`);
      } else {
        onNotify("Folder scan complete — no new clips found");
      }
      await Promise.all([loadClips(), onGamesChanged()]);
    } catch (err) {
      onNotify(
        `Folder scan failed: ${err instanceof Error ? err.message : String(err)}`,
        true,
      );
    } finally {
      setScanning(false);
    }
  };

  const handleRename = async (clip: ClipRecord, newTitle: string) => {
    try {
      await client.updateClip({
        id: clip.id,
        title: newTitle,
        gameId: null,
        tags: null,
      });
      setClips((prev) =>
        prev.map((c) => (c.id === clip.id ? { ...c, title: newTitle } : c)),
      );
      onNotify(`Renamed clip to "${newTitle}"`);
    } catch (err) {
      onNotify(
        `Failed to rename clip: ${err instanceof Error ? err.message : String(err)}`,
        true,
      );
    }
  };

  const handleDelete = async (clip: ClipRecord, permanent: boolean) => {
    try {
      await client.deleteClip(clip.id, permanent);
      setClips((prev) => prev.filter((c) => c.id !== clip.id));
      onGamesChanged();
      onNotify(
        permanent
          ? `Permanently deleted "${clip.title}"`
          : `Moved "${clip.title}" to Trash`,
      );
    } catch (err) {
      onNotify(
        `Failed to delete clip: ${err instanceof Error ? err.message : String(err)}`,
        true,
      );
    }
  };

  const handleRestore = async (clip: ClipRecord) => {
    try {
      await client.restoreClip(clip.id);
      setClips((prev) => prev.filter((c) => c.id !== clip.id));
      onGamesChanged();
      onNotify(`Restored "${clip.title}"`);
    } catch (err) {
      onNotify(
        `Failed to restore clip: ${err instanceof Error ? err.message : String(err)}`,
        true,
      );
    }
  };

  const visibleGames = useMemo(
    () => games.filter((g) => g.clipCount > 0 || g.id === selectedGameId),
    [games, selectedGameId],
  );

  const allClipsBadgeCount = useMemo(() => {
    const fromGames = games.reduce((sum, g) => sum + g.clipCount, 0);
    return Math.max(totalActiveCount, fromGames);
  }, [games, totalActiveCount]);

  const groupedClips = useMemo(() => {
    if (sort === "newest" || sort === "oldest") {
      const groups: Array<{ key: string; label: string; items: ClipRecord[] }> = [];
      const index = new Map<string, number>();
      for (const clip of clips) {
        const label = formatDateHeading(clip.createdAt);
        const existingIdx = index.get(label);
        if (existingIdx === undefined) {
          index.set(label, groups.length);
          groups.push({ key: label, label, items: [clip] });
        } else {
          groups[existingIdx].items.push(clip);
        }
      }
      return groups;
    }

    if (sort === "game") {
      const groups: Array<{ key: string; label: string; items: ClipRecord[] }> = [];
      const index = new Map<string, number>();
      for (const clip of clips) {
        const label = resolveGameName(clip.gameId);
        const existingIdx = index.get(label);
        if (existingIdx === undefined) {
          index.set(label, groups.length);
          groups.push({ key: label, label, items: [clip] });
        } else {
          groups[existingIdx].items.push(clip);
        }
      }
      return groups;
    }

    return [{ key: "all", label: "", items: clips }];
  }, [clips, resolveGameName, sort]);

  return (
    <section className="hub-container">
      <div className="hub-header">
        <div>
          <h1 className="page-title">{showTrash ? "Trash" : "Clip Hub"}</h1>
          <p className="subtitle">
            {showTrash
              ? "Restore soft-deleted clips or remove them permanently"
              : "Browse clips by game, search tags, preview on hover, and trim with live audio mixing"}
          </p>
        </div>
        <div className="hub-header-actions">
          <button
            className="btn-secondary"
            onClick={() => void handleScanFolder()}
            disabled={!runtime || scanning}
          >
            {scanning ? "Scanning..." : "Scan Folder"}
          </button>
          <button className="btn-secondary" onClick={onOpenFolder}>
            Open Folder
          </button>
        </div>
      </div>

      <div className="game-pills-bar" role="tablist" aria-label="Filter clips by game">
        <button
          className={`game-pill ${!showTrash && selectedGameId === null ? "active" : ""}`}
          onClick={() => {
            setShowTrash(false);
            setSelectedGameId(null);
          }}
        >
          <span>All Clips</span>
          {allClipsBadgeCount > 0 && <span className="pill-count">{allClipsBadgeCount}</span>}
        </button>

        {visibleGames.map((game) => (
          <button
            key={game.id}
            className={`game-pill ${!showTrash && selectedGameId === game.id ? "active" : ""}`}
            onClick={() => {
              setShowTrash(false);
              setSelectedGameId(game.id);
            }}
          >
            <span>{game.name}</span>
            <span className="pill-count">{game.clipCount}</span>
          </button>
        ))}

        {(uncategorizedCount > 0 || selectedGameId === "__uncategorized__") && (
          <button
            className={`game-pill ${!showTrash && selectedGameId === "__uncategorized__" ? "active" : ""}`}
            onClick={() => {
              setShowTrash(false);
              setSelectedGameId("__uncategorized__");
            }}
          >
            <span>Uncategorized</span>
            {uncategorizedCount > 0 && <span className="pill-count">{uncategorizedCount}</span>}
          </button>
        )}

        <button
          className={`game-pill game-pill-trash ${showTrash ? "active" : ""}`}
          onClick={() => setShowTrash((prev) => !prev)}
        >
          <span>Trash</span>
        </button>
      </div>

      <div className="hub-toolbar">
        <div className="hub-search-wrap">
          <svg viewBox="0 0 24 24" className="search-icon" aria-hidden="true">
            <path
              fill="none"
              stroke="currentColor"
              strokeWidth="2"
              strokeLinecap="round"
              d="m21 21-4.35-4.35M10.5 18a7.5 7.5 0 1 1 0-15 7.5 7.5 0 0 1 0 15Z"
            />
          </svg>
          <input
            type="search"
            className="hub-search-input"
            placeholder="Search clips by title, game, or tag..."
            value={searchInput}
            onChange={(e) => setSearchInput(e.target.value)}
          />
        </div>

        <div className="hub-toolbar-right">
          <select
            className="hub-sort-select"
            value={sort}
            aria-label="Sort clips"
            onChange={(e) => setSort(e.target.value as SortOption)}
          >
            <option value="newest">Newest first</option>
            <option value="oldest">Oldest first</option>
            <option value="game">By game</option>
            <option value="duration">Longest duration</option>
            <option value="size">Largest file</option>
          </select>

          <div className="view-toggle" role="group" aria-label="View layout">
            <button
              className={`view-toggle-btn ${viewMode === "grid" ? "active" : ""}`}
              onClick={() => setViewMode("grid")}
              title="Grid view"
            >
              Grid
            </button>
            <button
              className={`view-toggle-btn ${viewMode === "list" ? "active" : ""}`}
              onClick={() => setViewMode("list")}
              title="List view"
            >
              List
            </button>
          </div>
        </div>
      </div>

      {error && <p className="error">{error}</p>}

      {!runtime ? (
        <div className="hub-empty">
          <h3>Connecting to Pris daemon…</h3>
          <p className="muted">
            Once connected, your recorded clips will appear here grouped by game and date.
          </p>
        </div>
      ) : loading && clips.length === 0 ? (
        <div className="hub-empty">
          <p className="muted">Loading clips…</p>
        </div>
      ) : clips.length === 0 ? (
        <div className="hub-empty">
          <h3>{showTrash ? "Trash is empty" : "No clips found"}</h3>
          <p className="muted">
            {showTrash
              ? "Deleted clips will appear here so you can restore or remove them permanently."
              : debouncedSearch
                ? `No clips matched "${debouncedSearch}". Try a different search or clear the filter.`
                : `Play a game and press ${hotkeyLabel} to capture a clip, or click Scan Folder to import existing .mp4 files.`}
          </p>
          {!showTrash && !debouncedSearch && (
            <button
              className="btn-secondary"
              onClick={() => void handleScanFolder()}
              disabled={scanning}
            >
              {scanning ? "Scanning..." : "Scan Folder"}
            </button>
          )}
        </div>
      ) : (
        <div className="hub-groups">
          {groupedClips.map((group) => (
            <section key={group.key} className="hub-group">
              {group.label && (
                <div className="hub-group-heading">
                  <h2>{group.label}</h2>
                  <span className="hub-group-count">{group.items.length}</span>
                </div>
              )}
              <div
                className={
                  viewMode === "grid" ? "clips-grid" : "clips-list-layout"
                }
              >
                {group.items.map((clip) => (
                  <ClipCard
                    key={clip.id}
                    clip={clip}
                    gameLabel={resolveGameName(clip.gameId)}
                    runtime={runtime}
                    viewMode={viewMode}
                    inTrash={showTrash}
                    onOpen={onOpenClip}
                    onRename={handleRename}
                    onDelete={handleDelete}
                    onRestore={handleRestore}
                  />
                ))}
              </div>
            </section>
          ))}
        </div>
      )}
    </section>
  );
}
