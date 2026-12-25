use std::collections::HashSet;
use std::path::PathBuf;

use crate::scanner::WindowCandidate;
use crate::{
    load_blocklist_file, load_games_file, Blocklist, GameCaptureOverrides, GameCatalog,
    GameDefinition, MatchRule,
};

const BUILTIN_BLOCKLIST: &[&str] = &["pris-desktop.exe", "pris-daemon.exe"];

const EMBEDDED_GAMES_JSON: &str = include_str!("../../../data/games/games.json");
const EMBEDDED_BLOCKLIST_JSON: &str = include_str!("../../../data/games/blocklist.json");

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchedTarget {
    pub game_id: String,
    pub game_name: String,
    pub window: WindowCandidate,
    pub score: u32,
    pub overrides: GameCaptureOverrides,
}

pub struct GameMatcher {
    catalog: GameCatalog,
    blocklist: Blocklist,
}

impl GameMatcher {
    pub fn new(catalog: GameCatalog, blocklist: Blocklist) -> Self {
        Self { catalog, blocklist }
    }

    pub fn is_blocklisted(&self, exe_name: &str) -> bool {
        if BUILTIN_BLOCKLIST
            .iter()
            .any(|blocked| exe_name.eq_ignore_ascii_case(blocked))
        {
            return true;
        }
        self.blocklist
            .entries
            .iter()
            .any(|entry| exe_name.eq_ignore_ascii_case(&entry.executable))
    }

    pub fn match_game(&self, window: &WindowCandidate) -> Option<&GameDefinition> {
        self.catalog
            .games
            .iter()
            .find(|game| game_matches_window(game, window))
    }

    pub fn score_candidate(window: &WindowCandidate, is_known_game: bool, is_pinned: bool) -> u32 {
        if !window.is_visible || window.is_minimized {
            return 0;
        }

        let base: u32 = if is_known_game {
            if window.is_foreground {
                if window.is_fullscreen_or_borderless {
                    1000
                } else {
                    850
                }
            } else {
                600
            }
        } else if is_pinned {
            100
        } else {
            0
        };

        if base == 0 {
            0
        } else if is_pinned {
            base.saturating_add(500)
        } else {
            base
        }
    }

    pub fn select_best(
        &self,
        windows: &[WindowCandidate],
        cooldown_game_ids: &HashSet<String>,
        pinned_pid: Option<u32>,
    ) -> Option<MatchedTarget> {
        let mut best: Option<MatchedTarget> = None;

        for window in windows {
            let is_pinned = pinned_pid == Some(window.pid);
            if !is_pinned && self.is_blocklisted(&window.exe_name) {
                continue;
            }

            let matched_game = self.match_game(window);
            if let Some(game) = matched_game {
                if cooldown_game_ids.contains(&game.id) {
                    continue;
                }
            }

            let is_known_game = matched_game.is_some();
            let score = Self::score_candidate(window, is_known_game, is_pinned);
            if score == 0 {
                continue;
            }

            let candidate = if let Some(game) = matched_game {
                MatchedTarget {
                    game_id: game.id.clone(),
                    game_name: game.name.clone(),
                    window: window.clone(),
                    score,
                    overrides: game.overrides.clone(),
                }
            } else {
                let fallback_id = if window.exe_name.trim().is_empty() {
                    format!("pinned-{}", window.pid)
                } else {
                    format!("pinned:{}", window.exe_name.to_ascii_lowercase())
                };
                if cooldown_game_ids.contains(&fallback_id) {
                    continue;
                }
                let fallback_name = if !window.title.trim().is_empty() {
                    window.title.clone()
                } else {
                    window.exe_name.clone()
                };
                MatchedTarget {
                    game_id: fallback_id,
                    game_name: fallback_name,
                    window: window.clone(),
                    score,
                    overrides: GameCaptureOverrides::default(),
                }
            };

            let should_replace = match &best {
                None => true,
                Some(current) => candidate_sort_key(&candidate) > candidate_sort_key(current),
            };
            if should_replace {
                best = Some(candidate);
            }
        }

        best
    }
}

fn candidate_sort_key(target: &MatchedTarget) -> (u32, u64, std::cmp::Reverse<u32>) {
    let area = u64::from(target.window.width) * u64::from(target.window.height);
    (target.score, area, std::cmp::Reverse(target.window.pid))
}

fn rule_matches_window(rule: &MatchRule, window: &WindowCandidate) -> bool {
    match rule {
        MatchRule::Process(v) => window.exe_name.eq_ignore_ascii_case(v),
        MatchRule::WindowClass(v) => window.window_class.eq_ignore_ascii_case(v),
        MatchRule::FuzzyCaption(v) => window
            .title
            .to_ascii_lowercase()
            .contains(&v.to_ascii_lowercase()),
        MatchRule::UwpPackage(v) => window.uwp_package.as_deref().is_some_and(|p| {
            p.to_ascii_lowercase()
                .contains(&v.to_ascii_lowercase())
        }),
    }
}

fn game_matches_window(game: &GameDefinition, window: &WindowCandidate) -> bool {
    if game.rules.is_empty() {
        return false;
    }

    let mut has_process = false;
    let mut matched_process = false;
    let mut has_class = false;
    let mut matched_class = false;
    let mut has_caption = false;
    let mut matched_caption = false;
    let mut has_uwp = false;
    let mut matched_uwp = false;

    for rule in &game.rules {
        match rule {
            MatchRule::Process(_) => {
                has_process = true;
                matched_process |= rule_matches_window(rule, window);
            }
            MatchRule::WindowClass(_) => {
                has_class = true;
                matched_class |= rule_matches_window(rule, window);
            }
            MatchRule::FuzzyCaption(_) => {
                has_caption = true;
                matched_caption |= rule_matches_window(rule, window);
            }
            MatchRule::UwpPackage(_) => {
                has_uwp = true;
                matched_uwp |= rule_matches_window(rule, window);
            }
        }
    }

    (!has_process || matched_process)
        && (!has_class || matched_class)
        && (!has_caption || matched_caption)
        && (!has_uwp || matched_uwp)
}

pub fn load_default_catalog_and_blocklist() -> (GameCatalog, Blocklist) {
    let mut base_dirs: Vec<PathBuf> = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        base_dirs.push(cwd);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            base_dirs.push(parent.to_path_buf());
        }
    }

    let catalog = base_dirs
        .iter()
        .find_map(|dir| {
            let path = dir.join("data").join("games").join("games.json");
            load_games_file(&path).ok()
        })
        .unwrap_or_else(|| {
            let parsed: GameCatalog = serde_json::from_str(EMBEDDED_GAMES_JSON)
                .expect("embedded games.json must be valid JSON");
            parsed
                .validate()
                .expect("embedded games.json must pass validation");
            parsed
        });

    let blocklist = base_dirs
        .iter()
        .find_map(|dir| {
            let path = dir.join("data").join("games").join("blocklist.json");
            load_blocklist_file(&path).ok()
        })
        .unwrap_or_else(|| {
            let parsed: Blocklist = serde_json::from_str(EMBEDDED_BLOCKLIST_JSON)
                .expect("embedded blocklist.json must be valid JSON");
            parsed
                .validate()
                .expect("embedded blocklist.json must pass validation");
            parsed
        });

    (catalog, blocklist)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_matcher() -> GameMatcher {
        let (catalog, blocklist) = load_default_catalog_and_blocklist();
        GameMatcher::new(catalog, blocklist)
    }

    fn make_window(exe_name: &str, title: &str, pid: u32) -> WindowCandidate {
        WindowCandidate {
            hwnd: pid as isize,
            pid,
            exe_name: exe_name.to_string(),
            exe_path: Some(format!(r"C:\Games\{exe_name}")),
            window_class: String::new(),
            title: title.to_string(),
            width: 1920,
            height: 1080,
            is_foreground: false,
            is_fullscreen_or_borderless: false,
            is_minimized: false,
            is_visible: true,
            uwp_package: None,
        }
    }

    #[test]
    fn load_default_catalog_and_blocklist_succeeds() {
        let (catalog, blocklist) = load_default_catalog_and_blocklist();
        assert!(catalog.games.len() >= 5);
        assert!(blocklist.entries.len() >= 5);
    }

    #[test]
    fn process_and_minecraft_caption_disambiguation() {
        let matcher = default_matcher();

        let cs2 = make_window("CS2.EXE", "Counter-Strike 2", 10);
        let matched = matcher.select_best(&[cs2], &HashSet::new(), None).unwrap();
        assert_eq!(matched.game_id, "cs2");

        // javaw.exe without "Minecraft" in caption must NOT match Minecraft
        let random_java = make_window("javaw.exe", "IntelliJ IDEA", 11);
        assert!(matcher
            .select_best(&[random_java], &HashSet::new(), None)
            .is_none());

        // javaw.exe WITH "minecraft" (case-insensitive) matches Minecraft
        let mc = make_window("javaw.exe", "minecraft 1.21.1 - Singleplayer", 12);
        let matched_mc = matcher.select_best(&[mc], &HashSet::new(), None).unwrap();
        assert_eq!(matched_mc.game_id, "minecraft");
    }

    #[test]
    fn window_class_uwp_and_or_within_same_kind() {
        let catalog = GameCatalog {
            version: 1,
            games: vec![
                GameDefinition {
                    id: "class-game".to_string(),
                    name: "Class Game".to_string(),
                    rules: vec![
                        MatchRule::Process("alt1.exe".to_string()),
                        MatchRule::Process("alt2.exe".to_string()),
                        MatchRule::WindowClass("UnityWndClass".to_string()),
                    ],
                    overrides: GameCaptureOverrides::default(),
                },
                GameDefinition {
                    id: "uwp-game".to_string(),
                    name: "UWP Game".to_string(),
                    rules: vec![MatchRule::UwpPackage("Microsoft.MinecraftUWP".to_string())],
                    overrides: GameCaptureOverrides::default(),
                },
            ],
        };
        let blocklist = Blocklist {
            version: 1,
            entries: vec![crate::BlocklistEntry {
                executable: "chrome.exe".to_string(),
                reason: "browser".to_string(),
            }],
        };
        let matcher = GameMatcher::new(catalog, blocklist);

        // Matches second Process rule (OR) AND WindowClass (AND across kinds)
        let mut class_win = make_window("alt2.exe", "My Unity Game", 20);
        class_win.window_class = "unitywndclass".to_string();
        assert_eq!(
            matcher
                .select_best(&[class_win], &HashSet::new(), None)
                .unwrap()
                .game_id,
            "class-game"
        );

        // Wrong window class does not match
        let mut wrong_class = make_window("alt1.exe", "Launcher", 21);
        wrong_class.window_class = "Qt5QWindowIcon".to_string();
        assert!(matcher
            .select_best(&[wrong_class], &HashSet::new(), None)
            .is_none());

        // UWP package substring match (case-insensitive)
        let mut uwp = make_window("Minecraft.Windows.exe", "Minecraft", 22);
        uwp.uwp_package = Some("microsoft.minecraftuwp_1.20.0_x64__8wekyb3d8bbwe".to_string());
        assert_eq!(
            matcher
                .select_best(&[uwp], &HashSet::new(), None)
                .unwrap()
                .game_id,
            "uwp-game"
        );
    }

    #[test]
    fn blocklist_filters_known_and_builtin_exes_unless_pinned() {
        let matcher = default_matcher();
        assert!(matcher.is_blocklisted("CHROME.EXE"));
        assert!(matcher.is_blocklisted("pris-desktop.exe"));
        assert!(matcher.is_blocklisted("PRIS-DAEMON.EXE"));
        assert!(!matcher.is_blocklisted("cs2.exe"));

        let browser = make_window("chrome.exe", "YouTube", 30);
        assert!(matcher
            .select_best(std::slice::from_ref(&browser), &HashSet::new(), None)
            .is_none());

        // Explicitly pinned PID bypasses blocklist
        let pinned = matcher
            .select_best(&[browser], &HashSet::new(), Some(30))
            .unwrap();
        assert_eq!(pinned.score, 600); // 100 base + 500 pinned boost
    }

    #[test]
    fn scoring_ranking_and_tie_breaking() {
        let matcher = default_matcher();

        let mut fg_fs = make_window("cs2.exe", "Counter-Strike 2", 100);
        fg_fs.is_foreground = true;
        fg_fs.is_fullscreen_or_borderless = true;

        let mut fg_win = make_window("r5apex.exe", "Apex Legends", 101);
        fg_win.is_foreground = true;
        fg_win.is_fullscreen_or_borderless = false;

        let bg = make_window("Overwatch.exe", "Overwatch", 102);

        let mut minimized = make_window("RocketLeague.exe", "Rocket League", 103);
        minimized.is_foreground = true;
        minimized.is_fullscreen_or_borderless = true;
        minimized.is_minimized = true;

        assert_eq!(GameMatcher::score_candidate(&fg_fs, true, false), 1000);
        assert_eq!(GameMatcher::score_candidate(&fg_win, true, false), 850);
        assert_eq!(GameMatcher::score_candidate(&bg, true, false), 600);
        assert_eq!(GameMatcher::score_candidate(&minimized, true, false), 0);
        assert_eq!(GameMatcher::score_candidate(&bg, true, true), 1100);
        assert_eq!(GameMatcher::score_candidate(&minimized, true, true), 0);

        let best = matcher
            .select_best(&[bg.clone(), fg_win.clone(), fg_fs.clone(), minimized], &HashSet::new(), None)
            .unwrap();
        assert_eq!(best.game_id, "cs2");

        // Cooldown skips cs2 -> falls through to fg_win (r5apex)
        let mut cooldown = HashSet::new();
        cooldown.insert("cs2".to_string());
        let next_best = matcher
            .select_best(&[bg.clone(), fg_win.clone(), fg_fs.clone()], &cooldown, None)
            .unwrap();
        assert_eq!(next_best.game_id, "apex-legends");

        // Pinned boost puts background Overwatch (1100) above foreground CS2 (1000)
        let pinned_best = matcher
            .select_best(&[bg, fg_win, fg_fs], &HashSet::new(), Some(102))
            .unwrap();
        assert_eq!(pinned_best.game_id, "overwatch-2");
        assert_eq!(pinned_best.score, 1100);

        // Tie-break by area DESC, then pid ASC
        let mut small_low_pid = make_window("cs2.exe", "CS2", 1);
        small_low_pid.width = 1280;
        small_low_pid.height = 720;

        let mut large_pid_20 = make_window("r5apex.exe", "Apex", 20);
        large_pid_20.width = 2560;
        large_pid_20.height = 1440;

        let mut large_pid_10 = make_window("Overwatch.exe", "OW", 10);
        large_pid_10.width = 2560;
        large_pid_10.height = 1440;

        let winner = matcher
            .select_best(&[small_low_pid, large_pid_20, large_pid_10], &HashSet::new(), None)
            .unwrap();
        assert_eq!(winner.window.pid, 10);
    }
}
