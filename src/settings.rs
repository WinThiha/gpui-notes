//! User preferences persisted in `%APPDATA%\Notes\settings.json`.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const SETTINGS_VERSION: u32 = 1;
pub const MIN_FONT_SIZE: u16 = 10;
pub const MAX_FONT_SIZE: u16 = 28;
pub const DEFAULT_FONT_SIZE: u16 = 14;
pub const DEFAULT_AUTOSAVE_MS: u64 = 600;
pub const AUTOSAVE_PRESETS_MS: &[u64] = &[300, 600, 1000, 2000];
pub const MAX_BINDINGS_PER_ACTION: usize = 2;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemePreference {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemePreference {
    pub const ALL: [Self; 3] = [Self::System, Self::Light, Self::Dark];

    pub fn label(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::Light => "Light",
            Self::Dark => "Dark",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralSettings {
    pub notes_dir: Option<PathBuf>,
    pub check_updates_on_startup: bool,
    pub restore_panel_state: bool,
    pub show_sidebar: bool,
    pub show_list: bool,
}

impl Default for GeneralSettings {
    fn default() -> Self {
        Self {
            notes_dir: None,
            check_updates_on_startup: true,
            restore_panel_state: true,
            show_sidebar: true,
            show_list: true,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppearanceSettings {
    pub theme: ThemePreference,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EditorSettings {
    pub soft_wrap: bool,
    pub line_numbers: bool,
    pub font_size: u16,
    pub autosave_delay_ms: u64,
}

impl Default for EditorSettings {
    fn default() -> Self {
        Self {
            soft_wrap: true,
            line_numbers: true,
            font_size: DEFAULT_FONT_SIZE,
            autosave_delay_ms: DEFAULT_AUTOSAVE_MS,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub version: u32,
    pub general: GeneralSettings,
    pub appearance: AppearanceSettings,
    pub editor: EditorSettings,
    /// Only overrides from the built-in defaults.
    /// Absent key = use defaults; empty Vec = explicitly unbound.
    pub shortcuts: BTreeMap<String, Vec<String>>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            version: SETTINGS_VERSION,
            general: GeneralSettings::default(),
            appearance: AppearanceSettings::default(),
            editor: EditorSettings::default(),
            shortcuts: BTreeMap::new(),
        }
    }
}

impl Settings {
    pub fn sanitize(&mut self) {
        self.version = SETTINGS_VERSION;
        self.editor.font_size = self.editor.font_size.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
        self.editor.autosave_delay_ms = self.editor.autosave_delay_ms.clamp(200, 10_000);
        if let Some(dir) = &self.general.notes_dir
            && dir.as_os_str().is_empty()
        {
            self.general.notes_dir = None;
        }
        for bindings in self.shortcuts.values_mut() {
            let mut clean = Vec::new();
            for b in bindings.drain(..) {
                let canonical = crate::shortcuts::canonicalize_binding(&b);
                if !canonical.is_empty() && !clean.contains(&canonical) {
                    clean.push(canonical);
                }
                if clean.len() >= MAX_BINDINGS_PER_ACTION {
                    break;
                }
            }
            *bindings = clean;
        }
    }

    pub fn effective_notes_dir(&self, cli_arg: Option<&Path>) -> PathBuf {
        if let Some(dir) = cli_arg {
            return dir.to_path_buf();
        }
        if let Some(dir) = &self.general.notes_dir {
            return dir.clone();
        }
        default_notes_dir()
    }
}

pub fn default_notes_dir() -> PathBuf {
    let home = std::env::var_os("USERPROFILE").unwrap_or_default();
    PathBuf::from(home).join("Documents").join("Notes")
}

/// Standard per-user config file: `%APPDATA%\Notes\settings.json`
/// (falls back to `%LOCALAPPDATA%\Notes\settings.json`).
pub fn config_path() -> Option<PathBuf> {
    let base = std::env::var_os("APPDATA")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()))?;
    Some(PathBuf::from(base).join("Notes").join("settings.json"))
}

pub struct LoadOutcome {
    pub settings: Settings,
    pub path: Option<PathBuf>,
    pub warning: Option<String>,
}

pub fn load() -> LoadOutcome {
    let Some(path) = config_path() else {
        return LoadOutcome {
            settings: Settings::default(),
            path: None,
            warning: None,
        };
    };
    let (settings, warning) = load_from(&path);
    LoadOutcome {
        settings,
        path: Some(path),
        warning,
    }
}

pub fn load_from(path: &Path) -> (Settings, Option<String>) {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return (Settings::default(), None);
        }
        Err(err) => {
            return (
                Settings::default(),
                Some(format!("Could not read settings ({err}); using defaults.")),
            );
        }
    };
    match serde_json::from_str::<Settings>(&raw) {
        Ok(mut settings) => {
            settings.sanitize();
            (settings, None)
        }
        Err(err) => (
            Settings::default(),
            Some(format!(
                "Settings file could not be parsed ({err}); using defaults until you save a change."
            )),
        ),
    }
}

pub fn save_to(path: &Path, settings: &Settings) -> io::Result<()> {
    let mut clean = settings.clone();
    clean.sanitize();
    let json = serde_json::to_string_pretty(&clean)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;

    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "settings path has no parent"))?;
    fs::create_dir_all(parent)?;

    let mut temp = tempfile::Builder::new()
        .prefix(".settings-")
        .suffix(".tmp")
        .tempfile_in(parent)?;
    temp.write_all(json.as_bytes())?;
    temp.write_all(b"\n")?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|err| err.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_sanitize() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");

        let mut settings = Settings::default();
        settings.appearance.theme = ThemePreference::Dark;
        settings.editor.font_size = 99;
        settings.editor.autosave_delay_ms = 50;
        settings.shortcuts.insert(
            "quick_open".into(),
            vec!["ctrl-p".into(), "ctrl-shift-f".into(), "ctrl-k".into()],
        );

        save_to(&path, &settings).unwrap();
        let (loaded, warning) = load_from(&path);
        assert!(warning.is_none());
        assert_eq!(loaded.appearance.theme, ThemePreference::Dark);
        assert_eq!(loaded.editor.font_size, MAX_FONT_SIZE);
        assert_eq!(loaded.editor.autosave_delay_ms, 200);
        assert_eq!(
            loaded.shortcuts.get("quick_open").unwrap(),
            &vec!["ctrl-p".to_string(), "ctrl-shift-f".to_string()]
        );
    }

    #[test]
    fn partial_json_uses_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(&path, r#"{ "appearance": { "theme": "light" } }"#).unwrap();

        let (loaded, warning) = load_from(&path);
        assert!(warning.is_none());
        assert_eq!(loaded.appearance.theme, ThemePreference::Light);
        assert!(loaded.editor.soft_wrap);
        assert_eq!(loaded.editor.font_size, DEFAULT_FONT_SIZE);
    }

    #[test]
    fn corrupt_json_returns_warning_without_overwriting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(&path, "{ invalid json").unwrap();

        let (loaded, warning) = load_from(&path);
        assert!(warning.is_some());
        assert_eq!(loaded, Settings::default());
        assert_eq!(fs::read_to_string(&path).unwrap(), "{ invalid json");
    }
}
