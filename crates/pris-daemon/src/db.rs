use chrono::Utc;
use pris_ipc::{ClipRecord, GameOverrideConfig, GameSummary, PrisSettings};
use rusqlite::types::Value as SqlValue;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension, Row};
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::Mutex;
use thiserror::Error;

const MIGRATION_0001: &str = include_str!("../migrations/0001_initial.sql");
pub const LATEST_SCHEMA_VERSION: u32 = 1;
const SETTINGS_KEY: &str = "global";

#[derive(Debug, Error)]
pub enum DbError {
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("Settings JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("I/O error creating DB directory: {0}")]
    Io(#[from] std::io::Error),
    #[error("Database lock poisoned")]
    LockPoisoned,
}

pub struct Database {
    conn: Mutex<Connection>,
}

impl Database {
    pub fn open(path: &Path) -> Result<Self, DbError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let db = Self {
            conn: Mutex::new(conn),
        };
        db.run_migrations()?;
        Ok(db)
    }

    pub fn run_migrations(&self) -> Result<(), DbError> {
        let conn = self.conn.lock().map_err(|_| DbError::LockPoisoned)?;
        conn.execute(
            "CREATE TABLE IF NOT EXISTS schema_migrations (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL);",
            [],
        )?;

        let applied: Option<u32> = conn
            .query_row(
                "SELECT version FROM schema_migrations WHERE version = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;

        if applied.is_none() {
            conn.execute_batch(MIGRATION_0001)?;
            conn.execute(
                "INSERT INTO schema_migrations (version, applied_at) VALUES (?1, ?2)",
                params![1u32, Utc::now().to_rfc3339()],
            )?;
        }

        Ok(())
    }

    pub fn journal_mode(&self) -> Result<String, DbError> {
        let conn = self.conn.lock().map_err(|_| DbError::LockPoisoned)?;
        let mode: String = conn.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
        Ok(mode)
    }

    pub fn schema_version(&self) -> Result<u32, DbError> {
        let conn = self.conn.lock().map_err(|_| DbError::LockPoisoned)?;
        let ver: Option<u32> = conn
            .query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
                row.get(0)
            })
            .optional()?
            .flatten();
        Ok(ver.unwrap_or(0))
    }

    pub fn list_tables(&self) -> Result<Vec<String>, DbError> {
        let conn = self.conn.lock().map_err(|_| DbError::LockPoisoned)?;
        let mut stmt = conn.prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn table_columns(&self, table: &str) -> Result<Vec<String>, DbError> {
        let conn = self.conn.lock().map_err(|_| DbError::LockPoisoned)?;
        let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn get_setting(&self, key: &str) -> Result<Option<String>, DbError> {
        let conn = self.conn.lock().map_err(|_| DbError::LockPoisoned)?;
        let value: Option<String> = conn
            .query_row(
                "SELECT value_json FROM settings WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?;
        Ok(value)
    }

    pub fn set_setting(&self, key: &str, value_json: &str) -> Result<(), DbError> {
        let conn = self.conn.lock().map_err(|_| DbError::LockPoisoned)?;
        conn.execute(
            "INSERT INTO settings (key, value_json, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
            params![key, value_json, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    pub fn load_or_init_settings(&self) -> Result<PrisSettings, DbError> {
        if let Some(raw) = self.get_setting(SETTINGS_KEY)? {
            return Ok(serde_json::from_str(&raw)?);
        }
        let defaults = PrisSettings::default();
        self.save_settings(&defaults)?;
        Ok(defaults)
    }

    pub fn save_settings(&self, settings: &PrisSettings) -> Result<(), DbError> {
        let raw = serde_json::to_string(settings)?;
        self.set_setting(SETTINGS_KEY, &raw)
    }

    pub fn sync_games(&self, catalog: &pris_tracker::GameCatalog) -> Result<(), DbError> {
        let mut conn = self.conn.lock().map_err(|_| DbError::LockPoisoned)?;
        let tx = conn.transaction()?;
        let now = Utc::now().to_rfc3339();
        {
            let mut stmt = tx.prepare(
                "INSERT INTO games (id, name, rules_json, overrides_json, updated_at)
                 VALUES (?1, ?2, ?3, '{}', ?4)
                 ON CONFLICT(id) DO UPDATE SET
                     name = excluded.name,
                     rules_json = excluded.rules_json,
                     updated_at = excluded.updated_at",
            )?;
            for game in &catalog.games {
                let rules_json = serde_json::to_string(&game.rules)?;
                stmt.execute(params![game.id, game.name, rules_json, now])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn insert_clip(&self, clip: &ClipRecord) -> Result<(), DbError> {
        let conn = self.conn.lock().map_err(|_| DbError::LockPoisoned)?;
        if let Some(ref game_id) = clip.game_id {
            if !game_id.trim().is_empty() {
                conn.execute(
                    "INSERT OR IGNORE INTO games (id, name, rules_json, overrides_json, updated_at)
                     VALUES (?1, ?2, '[]', '{}', ?3)",
                    params![game_id, game_id, Utc::now().to_rfc3339()],
                )?;
            }
        }
        conn.execute(
            "INSERT INTO clips (
                id, title, file_path, game_id, session_id,
                duration_ms, trigger_at_ms, pre_roll_ms, post_roll_ms,
                created_at, width, height, fps, codec, size_bytes,
                thumbnail_path, storyboard_path, audio_tracks_json, deleted_at
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5,
                ?6, ?7, ?8, ?9,
                ?10, ?11, ?12, ?13, ?14, ?15,
                ?16, ?17, ?18, ?19
            )",
            params![
                clip.id,
                clip.title,
                clip.file_path,
                clip.game_id,
                clip.session_id,
                clip.duration_ms,
                clip.trigger_at_ms,
                clip.pre_roll_ms,
                clip.post_roll_ms,
                clip.created_at,
                clip.width,
                clip.height,
                clip.fps,
                clip.codec,
                clip.size_bytes,
                clip.thumbnail_path,
                clip.storyboard_path,
                clip.audio_tracks_json,
                clip.deleted_at,
            ],
        )?;
        Ok(())
    }

    pub fn list_clips(&self, limit: u32, offset: u32) -> Result<Vec<ClipRecord>, DbError> {
        self.list_clips_filtered(limit, offset, None, None, false, None)
    }

    pub fn list_clips_filtered(
        &self,
        limit: u32,
        offset: u32,
        game_id: Option<&str>,
        search: Option<&str>,
        include_deleted: bool,
        sort: Option<&str>,
    ) -> Result<Vec<ClipRecord>, DbError> {
        let conn = self.conn.lock().map_err(|_| DbError::LockPoisoned)?;
        let mut conditions: Vec<String> = Vec::new();
        let mut args: Vec<SqlValue> = Vec::new();

        if !include_deleted {
            conditions.push("deleted_at IS NULL".to_string());
        }

        if let Some(gid) = game_id.map(str::trim).filter(|s| !s.is_empty()) {
            if gid == "__uncategorized__" {
                conditions.push("game_id IS NULL".to_string());
            } else {
                args.push(SqlValue::Text(gid.to_string()));
                let idx = args.len();
                conditions.push(format!("game_id = ?{idx}"));
            }
        }

        if let Some(q) = search.map(str::trim).filter(|s| !s.is_empty()) {
            let pattern = format!("%{q}%");
            args.push(SqlValue::Text(pattern));
            let idx = args.len();
            conditions.push(format!(
                "(lower(title) LIKE lower(?{idx}) \
                 OR lower(COALESCE(game_id, '')) LIKE lower(?{idx}) \
                 OR EXISTS (\
                     SELECT 1 FROM clip_tags ct \
                     JOIN tags t ON t.id = ct.tag_id \
                     WHERE ct.clip_id = clips.id AND lower(t.name) LIKE lower(?{idx})\
                 ))"
            ));
        }

        let order_by = match sort.unwrap_or("newest") {
            "oldest" => "created_at ASC, rowid ASC",
            "game" => "COALESCE(game_id, '~~~') ASC, created_at DESC, rowid DESC",
            "duration" => "duration_ms DESC, created_at DESC, rowid DESC",
            "size" => "size_bytes DESC, created_at DESC, rowid DESC",
            _ => "created_at DESC, rowid DESC",
        };

        let where_sql = if conditions.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", conditions.join(" AND "))
        };

        args.push(SqlValue::Integer(i64::from(limit)));
        let limit_idx = args.len();
        args.push(SqlValue::Integer(i64::from(offset)));
        let offset_idx = args.len();

        let sql = format!(
            "SELECT
                id, title, file_path, game_id, session_id,
                duration_ms, trigger_at_ms, pre_roll_ms, post_roll_ms,
                created_at, width, height, fps, codec, size_bytes,
                thumbnail_path, storyboard_path, audio_tracks_json, deleted_at
             FROM clips
             {where_sql}
             ORDER BY {order_by}
             LIMIT ?{limit_idx} OFFSET ?{offset_idx}"
        );

        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(args.iter()), row_to_clip)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn list_games_with_counts(&self) -> Result<Vec<GameSummary>, DbError> {
        let conn = self.conn.lock().map_err(|_| DbError::LockPoisoned)?;
        let mut stmt = conn.prepare(
            "SELECT g.id, g.name, g.overrides_json, COUNT(c.id) AS clip_count
             FROM games g
             LEFT JOIN clips c ON c.game_id = g.id AND c.deleted_at IS NULL
             GROUP BY g.id, g.name, g.overrides_json
             ORDER BY clip_count DESC, g.name ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            let id: String = row.get(0)?;
            let name: String = row.get(1)?;
            let overrides_json: String = row.get(2)?;
            let clip_count: u32 = row.get(3)?;
            let overrides = serde_json::from_str::<GameOverrideConfig>(&overrides_json)
                .unwrap_or_default();
            Ok(GameSummary {
                id,
                name,
                clip_count,
                overrides,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn get_clip(&self, id: &str) -> Result<Option<ClipRecord>, DbError> {
        let conn = self.conn.lock().map_err(|_| DbError::LockPoisoned)?;
        let clip = conn
            .query_row(
                "SELECT
                    id, title, file_path, game_id, session_id,
                    duration_ms, trigger_at_ms, pre_roll_ms, post_roll_ms,
                    created_at, width, height, fps, codec, size_bytes,
                    thumbnail_path, storyboard_path, audio_tracks_json, deleted_at
                 FROM clips
                 WHERE id = ?1 AND deleted_at IS NULL",
                params![id],
                row_to_clip,
            )
            .optional()?;
        Ok(clip)
    }

    pub fn get_clip_any(&self, id: &str) -> Result<Option<ClipRecord>, DbError> {
        let conn = self.conn.lock().map_err(|_| DbError::LockPoisoned)?;
        let clip = conn
            .query_row(
                "SELECT
                    id, title, file_path, game_id, session_id,
                    duration_ms, trigger_at_ms, pre_roll_ms, post_roll_ms,
                    created_at, width, height, fps, codec, size_bytes,
                    thumbnail_path, storyboard_path, audio_tracks_json, deleted_at
                 FROM clips
                 WHERE id = ?1",
                params![id],
                row_to_clip,
            )
            .optional()?;
        Ok(clip)
    }

    pub fn has_clip_with_path(&self, file_path: &str) -> Result<bool, DbError> {
        let conn = self.conn.lock().map_err(|_| DbError::LockPoisoned)?;
        let found: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM clips WHERE lower(file_path) = lower(?1) LIMIT 1",
                params![file_path],
                |row| row.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }

    pub fn update_clip(
        &self,
        id: &str,
        title: Option<&str>,
        game_id: Option<&str>,
    ) -> Result<Option<ClipRecord>, DbError> {
        let conn = self.conn.lock().map_err(|_| DbError::LockPoisoned)?;
        let exists: Option<i64> = conn
            .query_row("SELECT 1 FROM clips WHERE id = ?1", params![id], |row| {
                row.get(0)
            })
            .optional()?;
        if exists.is_none() {
            return Ok(None);
        }

        if let Some(t) = title {
            let trimmed = t.trim();
            if !trimmed.is_empty() {
                conn.execute(
                    "UPDATE clips SET title = ?1 WHERE id = ?2",
                    params![trimmed, id],
                )?;
            }
        }

        if let Some(gid) = game_id {
            let trimmed = gid.trim();
            if trimmed.is_empty() {
                conn.execute("UPDATE clips SET game_id = NULL WHERE id = ?1", params![id])?;
            } else {
                conn.execute(
                    "INSERT OR IGNORE INTO games (id, name, rules_json, overrides_json, updated_at)
                     VALUES (?1, ?2, '[]', '{}', ?3)",
                    params![trimmed, trimmed, Utc::now().to_rfc3339()],
                )?;
                conn.execute(
                    "UPDATE clips SET game_id = ?1 WHERE id = ?2",
                    params![trimmed, id],
                )?;
            }
        }

        let clip = conn
            .query_row(
                "SELECT
                    id, title, file_path, game_id, session_id,
                    duration_ms, trigger_at_ms, pre_roll_ms, post_roll_ms,
                    created_at, width, height, fps, codec, size_bytes,
                    thumbnail_path, storyboard_path, audio_tracks_json, deleted_at
                 FROM clips
                 WHERE id = ?1",
                params![id],
                row_to_clip,
            )
            .optional()?;
        Ok(clip)
    }

    pub fn soft_delete_clip(&self, id: &str) -> Result<bool, DbError> {
        let conn = self.conn.lock().map_err(|_| DbError::LockPoisoned)?;
        let updated = conn.execute(
            "UPDATE clips SET deleted_at = ?1 WHERE id = ?2 AND deleted_at IS NULL",
            params![Utc::now().to_rfc3339(), id],
        )?;
        Ok(updated > 0)
    }

    pub fn hard_delete_clip(&self, id: &str) -> Result<Option<String>, DbError> {
        let conn = self.conn.lock().map_err(|_| DbError::LockPoisoned)?;
        let path: Option<String> = conn
            .query_row(
                "SELECT file_path FROM clips WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        if path.is_some() {
            conn.execute("DELETE FROM clips WHERE id = ?1", params![id])?;
        }
        Ok(path)
    }

    pub fn restore_clip(&self, id: &str) -> Result<bool, DbError> {
        let conn = self.conn.lock().map_err(|_| DbError::LockPoisoned)?;
        let updated = conn.execute(
            "UPDATE clips SET deleted_at = NULL WHERE id = ?1 AND deleted_at IS NOT NULL",
            params![id],
        )?;
        Ok(updated > 0)
    }

    pub fn update_clip_media_paths(
        &self,
        id: &str,
        thumbnail_path: Option<&str>,
        storyboard_path: Option<&str>,
    ) -> Result<(), DbError> {
        let conn = self.conn.lock().map_err(|_| DbError::LockPoisoned)?;
        if let Some(tp) = thumbnail_path {
            conn.execute(
                "UPDATE clips SET thumbnail_path = ?1 WHERE id = ?2",
                params![tp, id],
            )?;
        }
        if let Some(sp) = storyboard_path {
            conn.execute(
                "UPDATE clips SET storyboard_path = ?1 WHERE id = ?2",
                params![sp, id],
            )?;
        }
        Ok(())
    }

    pub fn get_clip_tags(&self, clip_id: &str) -> Result<Vec<String>, DbError> {
        let conn = self.conn.lock().map_err(|_| DbError::LockPoisoned)?;
        let mut stmt = conn.prepare(
            "SELECT t.name
             FROM clip_tags ct
             JOIN tags t ON t.id = ct.tag_id
             WHERE ct.clip_id = ?1
             ORDER BY t.name ASC",
        )?;
        let rows = stmt.query_map(params![clip_id], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn set_clip_tags(&self, clip_id: &str, tags: &[String]) -> Result<Vec<String>, DbError> {
        let normalized: Vec<String> = tags
            .iter()
            .map(|t| t.trim().to_ascii_lowercase())
            .filter(|t| !t.is_empty())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();

        let mut conn = self.conn.lock().map_err(|_| DbError::LockPoisoned)?;
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM clip_tags WHERE clip_id = ?1", params![clip_id])?;
        for tag in &normalized {
            tx.execute(
                "INSERT OR IGNORE INTO tags (name) VALUES (?1)",
                params![tag],
            )?;
            let tag_id: i64 = tx.query_row(
                "SELECT id FROM tags WHERE name = ?1",
                params![tag],
                |row| row.get(0),
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO clip_tags (clip_id, tag_id) VALUES (?1, ?2)",
                params![clip_id, tag_id],
            )?;
        }
        tx.commit()?;
        Ok(normalized)
    }

    pub fn update_game_override(
        &self,
        game_id: &str,
        overrides: &GameOverrideConfig,
    ) -> Result<GameOverrideConfig, DbError> {
        let conn = self.conn.lock().map_err(|_| DbError::LockPoisoned)?;
        let overrides_json = serde_json::to_string(overrides)?;
        let now = Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO games (id, name, rules_json, overrides_json, updated_at)
             VALUES (?1, ?2, '[]', ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET
                 overrides_json = excluded.overrides_json,
                 updated_at = excluded.updated_at",
            params![game_id, game_id, overrides_json, now],
        )?;
        Ok(overrides.clone())
    }

    pub fn get_game_override(&self, game_id: &str) -> Result<Option<GameOverrideConfig>, DbError> {
        let conn = self.conn.lock().map_err(|_| DbError::LockPoisoned)?;
        let raw: Option<String> = conn
            .query_row(
                "SELECT overrides_json FROM games WHERE id = ?1",
                params![game_id],
                |row| row.get(0),
            )
            .optional()?;
        match raw {
            Some(json) => Ok(Some(
                serde_json::from_str::<GameOverrideConfig>(&json).unwrap_or_default(),
            )),
            None => Ok(None),
        }
    }

    pub fn list_game_overrides(&self) -> Result<HashMap<String, GameOverrideConfig>, DbError> {
        let conn = self.conn.lock().map_err(|_| DbError::LockPoisoned)?;
        let mut stmt = conn.prepare("SELECT id, overrides_json FROM games ORDER BY id ASC")?;
        let rows = stmt.query_map([], |row| {
            let id: String = row.get(0)?;
            let raw: String = row.get(1)?;
            Ok((id, raw))
        })?;
        let mut out = HashMap::new();
        for r in rows {
            let (id, raw) = r?;
            if let Ok(ov) = serde_json::from_str::<GameOverrideConfig>(&raw) {
                if ov != GameOverrideConfig::default() {
                    out.insert(id, ov);
                }
            }
        }
        Ok(out)
    }

    /// Removes SQLite clip rows whose backing `.mp4` file no longer exists on disk,
    /// and best-effort cleans up their cached thumbnail/storyboard files.
    pub fn prune_missing_files(&self) -> Result<usize, DbError> {
        let missing: Vec<(String, Option<String>, Option<String>)> = {
            let conn = self.conn.lock().map_err(|_| DbError::LockPoisoned)?;
            let mut stmt = conn.prepare(
                "SELECT id, file_path, thumbnail_path, storyboard_path FROM clips",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })?;
            let mut to_delete = Vec::new();
            for r in rows {
                let (id, file_path, thumb, storyboard) = r?;
                if !Path::new(&file_path).is_file() {
                    to_delete.push((id, thumb, storyboard));
                }
            }
            if !to_delete.is_empty() {
                let mut del_stmt = conn.prepare("DELETE FROM clips WHERE id = ?1")?;
                for (id, _, _) in &to_delete {
                    del_stmt.execute(params![id])?;
                }
            }
            to_delete
        };

        for (_, thumb, storyboard) in &missing {
            for cached in [thumb, storyboard].into_iter().flatten() {
                let lower = cached.to_ascii_lowercase();
                if lower.contains("\\cache\\thumbs\\")
                    || lower.contains("\\cache\\storyboards\\")
                    || lower.contains("/cache/thumbs/")
                    || lower.contains("/cache/storyboards/")
                {
                    let _ = std::fs::remove_file(cached);
                }
            }
        }

        Ok(missing.len())
    }
}

fn row_to_clip(row: &Row<'_>) -> rusqlite::Result<ClipRecord> {
    Ok(ClipRecord {
        id: row.get(0)?,
        title: row.get(1)?,
        file_path: row.get(2)?,
        game_id: row.get(3)?,
        session_id: row.get(4)?,
        duration_ms: row.get(5)?,
        trigger_at_ms: row.get(6)?,
        pre_roll_ms: row.get(7)?,
        post_roll_ms: row.get(8)?,
        created_at: row.get(9)?,
        width: row.get(10)?,
        height: row.get(11)?,
        fps: row.get(12)?,
        codec: row.get(13)?,
        size_bytes: row.get(14)?,
        thumbnail_path: row.get(15)?,
        storyboard_path: row.get(16)?,
        audio_tracks_json: row.get(17)?,
        deleted_at: row.get(18)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_clip(id: &str, created_at: &str, deleted_at: Option<&str>) -> ClipRecord {
        ClipRecord {
            id: id.to_string(),
            title: format!("Clip {id}"),
            file_path: format!("C:\\clips\\{id}.mp4"),
            game_id: None,
            session_id: None,
            duration_ms: 15_000,
            trigger_at_ms: 12_000,
            pre_roll_ms: 10_000,
            post_roll_ms: 5_000,
            created_at: created_at.to_string(),
            width: 1920,
            height: 1080,
            fps: 60,
            codec: "h264".to_string(),
            size_bytes: 1_234_567,
            thumbnail_path: None,
            storyboard_path: None,
            audio_tracks_json: r#"[{"trackId":0,"kind":"gameProcess"}]"#.to_string(),
            deleted_at: deleted_at.map(str::to_string),
        }
    }

    #[test]
    fn clip_crud_and_pagination() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("test.db")).unwrap();

        let c1 = sample_clip("c1", "2026-12-21T20:00:01Z", None);
        let c2 = sample_clip("c2", "2026-12-21T20:00:02Z", None);
        let c3 = sample_clip("c3", "2026-12-21T20:00:03Z", Some("2026-12-21T20:01:00Z"));
        db.insert_clip(&c1).unwrap();
        db.insert_clip(&c2).unwrap();
        db.insert_clip(&c3).unwrap();

        assert_eq!(db.get_clip("c1").unwrap(), Some(c1.clone()));
        assert_eq!(db.get_clip("c3").unwrap(), None);
        assert_eq!(db.get_clip("missing").unwrap(), None);

        let all = db.list_clips(10, 0).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].id, "c2");
        assert_eq!(all[1].id, "c1");

        let page2 = db.list_clips(1, 1).unwrap();
        assert_eq!(page2.len(), 1);
        assert_eq!(page2[0], c1);
    }

    #[test]
    fn insert_clip_with_unknown_game_id_auto_creates_game_row() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("test.db")).unwrap();

        let mut clip = sample_clip("rl1", "2026-12-25T08:00:00Z", None);
        clip.game_id = Some("rocket-league".into());

        db.insert_clip(&clip).unwrap();
        let fetched = db.get_clip("rl1").unwrap().expect("clip should exist");
        assert_eq!(fetched.game_id, Some("rocket-league".into()));
    }

    #[test]
    fn sync_games_populates_catalog_entries() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("test.db")).unwrap();

        let (catalog, _blocklist) = pris_tracker::load_default_catalog_and_blocklist();
        db.sync_games(&catalog).unwrap();

        let conn = db.conn.lock().unwrap();
        let name: String = conn
            .query_row(
                "SELECT name FROM games WHERE id = ?1",
                params!["rocket-league"],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!name.trim().is_empty());
    }

    #[test]
    fn filtered_listing_sorts_search_tags_and_uncategorized() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("test.db")).unwrap();

        let mut c1 = sample_clip("c1", "2026-12-21T10:00:01Z", None);
        c1.title = "Ace on Mirage".into();
        c1.game_id = Some("cs2".into());
        c1.duration_ms = 5_000;
        c1.size_bytes = 500;

        let mut c2 = sample_clip("c2", "2026-12-21T10:00:02Z", None);
        c2.title = "Overtime Goal".into();
        c2.game_id = Some("rocket-league".into());
        c2.duration_ms = 25_000;
        c2.size_bytes = 9_000;

        let mut c3 = sample_clip("c3", "2026-12-21T10:00:03Z", None);
        c3.title = "Desktop Test".into();
        c3.game_id = None;
        c3.duration_ms = 10_000;
        c3.size_bytes = 2_000;

        let mut c4 = sample_clip("c4", "2026-12-21T10:00:04Z", Some("2026-12-21T11:00:00Z"));
        c4.title = "Deleted Clutch".into();
        c4.game_id = Some("cs2".into());

        db.insert_clip(&c1).unwrap();
        db.insert_clip(&c2).unwrap();
        db.insert_clip(&c3).unwrap();
        db.insert_clip(&c4).unwrap();

        let saved_tags = db
            .set_clip_tags("c2", &["  CLUTCH ".into(), "aerial".into(), "clutch".into(), "".into()])
            .unwrap();
        assert_eq!(saved_tags, vec!["aerial", "clutch"]);
        assert_eq!(db.get_clip_tags("c2").unwrap(), vec!["aerial", "clutch"]);

        // Default excludes deleted
        let active = db.list_clips_filtered(50, 0, None, None, false, None).unwrap();
        assert_eq!(active.len(), 3);
        assert_eq!(active[0].id, "c3");

        // include_deleted returns all rows
        let with_del = db.list_clips_filtered(50, 0, None, None, true, None).unwrap();
        assert_eq!(with_del.len(), 4);
        assert_eq!(with_del[0].id, "c4");

        // Oldest sort
        let oldest = db
            .list_clips_filtered(50, 0, None, None, false, Some("oldest"))
            .unwrap();
        assert_eq!(oldest[0].id, "c1");

        // Duration sort
        let by_dur = db
            .list_clips_filtered(50, 0, None, None, false, Some("duration"))
            .unwrap();
        assert_eq!(by_dur[0].id, "c2");

        // Size sort
        let by_size = db
            .list_clips_filtered(50, 0, None, None, false, Some("size"))
            .unwrap();
        assert_eq!(by_size[0].id, "c2");

        // Game sort (nulls last)
        let by_game = db
            .list_clips_filtered(50, 0, None, None, false, Some("game"))
            .unwrap();
        assert_eq!(by_game[0].id, "c1");
        assert_eq!(by_game[2].id, "c3");

        // Filter uncategorized
        let uncat = db
            .list_clips_filtered(50, 0, Some("__uncategorized__"), None, false, None)
            .unwrap();
        assert_eq!(uncat.len(), 1);
        assert_eq!(uncat[0].id, "c3");

        // Filter by game id
        let cs2 = db
            .list_clips_filtered(50, 0, Some("cs2"), None, false, None)
            .unwrap();
        assert_eq!(cs2.len(), 1);
        assert_eq!(cs2[0].id, "c1");

        // Search by title, game_id, and tag
        let s_title = db
            .list_clips_filtered(50, 0, None, Some("mirage"), false, None)
            .unwrap();
        assert_eq!(s_title.len(), 1);
        assert_eq!(s_title[0].id, "c1");

        let s_game = db
            .list_clips_filtered(50, 0, None, Some("ROCKET"), false, None)
            .unwrap();
        assert_eq!(s_game.len(), 1);
        assert_eq!(s_game[0].id, "c2");

        let s_tag = db
            .list_clips_filtered(50, 0, None, Some("AERIAL"), false, None)
            .unwrap();
        assert_eq!(s_tag.len(), 1);
        assert_eq!(s_tag[0].id, "c2");

        // Games summary counts only active clips
        let games = db.list_games_with_counts().unwrap();
        let cs2_summary = games.iter().find(|g| g.id == "cs2").unwrap();
        assert_eq!(cs2_summary.clip_count, 1);
    }

    #[test]
    fn update_media_paths_soft_hard_delete_restore_and_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("test.db")).unwrap();

        let c1 = sample_clip("c1", "2026-12-21T10:00:01Z", None);
        db.insert_clip(&c1).unwrap();
        assert!(db.has_clip_with_path("c:\\clips\\c1.MP4").unwrap());

        // Update title and game
        let updated = db
            .update_clip("c1", Some("  Renamed Clip  "), Some("valorant"))
            .unwrap()
            .unwrap();
        assert_eq!(updated.title, "Renamed Clip");
        assert_eq!(updated.game_id.as_deref(), Some("valorant"));

        // Clear game id with empty string
        let cleared = db.update_clip("c1", None, Some("")).unwrap().unwrap();
        assert_eq!(cleared.game_id, None);
        assert_eq!(cleared.title, "Renamed Clip");

        // Media paths update independently
        db.update_clip_media_paths("c1", Some("C:\\t\\c1.jpg"), None)
            .unwrap();
        let after_thumb = db.get_clip("c1").unwrap().unwrap();
        assert_eq!(after_thumb.thumbnail_path.as_deref(), Some("C:\\t\\c1.jpg"));
        assert_eq!(after_thumb.storyboard_path, None);

        db.update_clip_media_paths("c1", None, Some("C:\\s\\c1.jpg"))
            .unwrap();
        let after_sb = db.get_clip("c1").unwrap().unwrap();
        assert_eq!(after_sb.thumbnail_path.as_deref(), Some("C:\\t\\c1.jpg"));
        assert_eq!(after_sb.storyboard_path.as_deref(), Some("C:\\s\\c1.jpg"));

        // Soft delete + get_clip_any + restore
        assert!(db.soft_delete_clip("c1").unwrap());
        assert!(!db.soft_delete_clip("c1").unwrap());
        assert_eq!(db.get_clip("c1").unwrap(), None);
        assert!(db.get_clip_any("c1").unwrap().unwrap().deleted_at.is_some());

        assert!(db.restore_clip("c1").unwrap());
        assert!(!db.restore_clip("c1").unwrap());
        assert!(db.get_clip("c1").unwrap().unwrap().deleted_at.is_none());

        // Hard delete returns file_path
        let deleted_path = db.hard_delete_clip("c1").unwrap();
        assert_eq!(deleted_path.as_deref(), Some("C:\\clips\\c1.mp4"));
        assert_eq!(db.hard_delete_clip("c1").unwrap(), None);
        assert_eq!(db.get_clip_any("c1").unwrap(), None);

        // Game overrides CRUD
        let ov = GameOverrideConfig {
            pre_roll_sec: Some(45),
            post_roll_sec: Some(10),
            capture_mode: Some(pris_ipc::CaptureModeKind::DxgiDuplication),
            auto_record: Some(false),
        };
        let saved = db.update_game_override("apex-legends", &ov).unwrap();
        assert_eq!(saved, ov);
        assert_eq!(db.get_game_override("apex-legends").unwrap(), Some(ov.clone()));
        assert_eq!(db.get_game_override("missing").unwrap(), None);
        let map = db.list_game_overrides().unwrap();
        assert_eq!(map.get("apex-legends"), Some(&ov));
        assert!(!map.contains_key("valorant"));
    }

    #[test]
    fn prune_missing_files_removes_deleted_disk_clips_and_keeps_existing() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("test.db")).unwrap();

        let existing_path = dir.path().join("keep.mp4");
        std::fs::write(&existing_path, b"fake mp4").unwrap();
        let missing_path = dir.path().join("deleted.mp4");

        let mut keep = sample_clip("keep", "2026-12-25T10:00:00Z", None);
        keep.file_path = existing_path.to_string_lossy().to_string();
        let mut gone = sample_clip("gone", "2026-12-25T10:00:01Z", None);
        gone.file_path = missing_path.to_string_lossy().to_string();
        let thumb_cache = dir.path().join("cache").join("thumbs").join("gone-v2.jpg");
        std::fs::create_dir_all(thumb_cache.parent().unwrap()).unwrap();
        std::fs::write(&thumb_cache, b"jpeg").unwrap();
        gone.thumbnail_path = Some(thumb_cache.to_string_lossy().to_string());

        db.insert_clip(&keep).unwrap();
        db.insert_clip(&gone).unwrap();

        let pruned = db.prune_missing_files().unwrap();
        assert_eq!(pruned, 1);
        assert!(db.get_clip_any("keep").unwrap().is_some());
        assert!(db.get_clip_any("gone").unwrap().is_none());
        assert!(!thumb_cache.exists());
    }
}
