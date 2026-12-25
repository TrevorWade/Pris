use chrono::Utc;
use pris_ipc::{ClipRecord, PrisSettings};
use rusqlite::{params, Connection, OptionalExtension, Row};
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
        let conn = self.conn.lock().map_err(|_| DbError::LockPoisoned)?;
        let mut stmt = conn.prepare(
            "SELECT
                id, title, file_path, game_id, session_id,
                duration_ms, trigger_at_ms, pre_roll_ms, post_roll_ms,
                created_at, width, height, fps, codec, size_bytes,
                thumbnail_path, storyboard_path, audio_tracks_json, deleted_at
             FROM clips
             WHERE deleted_at IS NULL
             ORDER BY created_at DESC, rowid DESC
             LIMIT ?1 OFFSET ?2",
        )?;
        let rows = stmt.query_map(params![limit, offset], row_to_clip)?;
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
}
