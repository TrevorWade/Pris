use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;
use thiserror::Error;

pub mod guards;
pub mod matcher;
pub mod scanner;

pub use guards::{
    CaptureModeHint, MockPreflightInspector, PreflightInspector, PreflightReport,
    Win32PreflightInspector,
};
pub use matcher::{load_default_catalog_and_blocklist, GameMatcher, MatchedTarget};
pub use scanner::{MockWindowScanner, Win32WindowScanner, WindowCandidate, WindowScanner};

#[derive(Debug, Error)]
pub enum TrackerError {
    #[error("Failed to read tracker config file: {0}")]
    Io(#[from] std::io::Error),
    #[error("Failed to parse tracker JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Invalid game definition or blocklist: {0}")]
    Validation(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", content = "value", rename_all = "camelCase")]
pub enum MatchRule {
    Process(String),
    WindowClass(String),
    FuzzyCaption(String),
    UwpPackage(String),
}

impl MatchRule {
    pub fn value(&self) -> &str {
        match self {
            Self::Process(v) | Self::WindowClass(v) | Self::FuzzyCaption(v) | Self::UwpPackage(v) => {
                v.as_str()
            }
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GameCaptureOverrides {
    pub preferred_capture_mode: Option<String>,
    pub pre_roll_sec: Option<u32>,
    pub post_roll_sec: Option<u32>,
    pub open_gl_fallback: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GameDefinition {
    pub id: String,
    pub name: String,
    pub rules: Vec<MatchRule>,
    #[serde(default)]
    pub overrides: GameCaptureOverrides,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GameCatalog {
    pub version: u32,
    pub games: Vec<GameDefinition>,
}

impl GameCatalog {
    pub fn validate(&self) -> Result<(), TrackerError> {
        if self.games.is_empty() {
            return Err(TrackerError::Validation(
                "Game catalog must contain at least one game".to_string(),
            ));
        }
        let mut ids = std::collections::HashSet::new();
        for game in &self.games {
            if game.id.trim().is_empty() {
                return Err(TrackerError::Validation("Game id must not be empty".to_string()));
            }
            if !ids.insert(game.id.as_str()) {
                return Err(TrackerError::Validation(format!(
                    "Duplicate game id: {}",
                    game.id
                )));
            }
            if game.name.trim().is_empty() {
                return Err(TrackerError::Validation(format!(
                    "Game name must not be empty for {}",
                    game.id
                )));
            }
            if game.rules.is_empty() {
                return Err(TrackerError::Validation(format!(
                    "Game {} must define at least one match rule",
                    game.id
                )));
            }
            for rule in &game.rules {
                if rule.value().trim().is_empty() {
                    return Err(TrackerError::Validation(format!(
                        "Game {} contains an empty match rule value",
                        game.id
                    )));
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BlocklistEntry {
    pub executable: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Blocklist {
    pub version: u32,
    pub entries: Vec<BlocklistEntry>,
}

impl Blocklist {
    pub fn validate(&self) -> Result<(), TrackerError> {
        if self.entries.is_empty() {
            return Err(TrackerError::Validation(
                "Blocklist must contain at least one entry".to_string(),
            ));
        }
        for entry in &self.entries {
            if entry.executable.trim().is_empty() {
                return Err(TrackerError::Validation(
                    "Blocklist executable must not be empty".to_string(),
                ));
            }
            if entry.reason.trim().is_empty() {
                return Err(TrackerError::Validation(format!(
                    "Blocklist reason must not be empty for {}",
                    entry.executable
                )));
            }
        }
        Ok(())
    }
}

pub fn load_games_file(path: &Path) -> Result<GameCatalog, TrackerError> {
    let raw = fs::read_to_string(path)?;
    let catalog: GameCatalog = serde_json::from_str(&raw)?;
    catalog.validate()?;
    Ok(catalog)
}

pub fn load_blocklist_file(path: &Path) -> Result<Blocklist, TrackerError> {
    let raw = fs::read_to_string(path)?;
    let blocklist: Blocklist = serde_json::from_str(&raw)?;
    blocklist.validate()?;
    Ok(blocklist)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn data_games_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("data")
            .join("games")
    }

    #[test]
    fn seed_games_json_is_valid() {
        let catalog = load_games_file(&data_games_dir().join("games.json")).unwrap();
        assert!(catalog.games.len() >= 5);
    }

    #[test]
    fn seed_blocklist_json_is_valid() {
        let blocklist = load_blocklist_file(&data_games_dir().join("blocklist.json")).unwrap();
        assert!(blocklist.entries.len() >= 5);
    }

    #[test]
    fn rejects_empty_game_id() {
        let catalog = GameCatalog {
            version: 1,
            games: vec![GameDefinition {
                id: " ".to_string(),
                name: "Bad".to_string(),
                rules: vec![MatchRule::Process("bad.exe".to_string())],
                overrides: GameCaptureOverrides::default(),
            }],
        };
        assert!(catalog.validate().is_err());
    }
}
