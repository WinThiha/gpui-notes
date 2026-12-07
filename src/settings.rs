//! User preferences persisted in `%APPDATA%\Notes\settings.json`
//! and Windows logon startup registration.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::fs;
use std::io::{self, Write};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const SETTINGS_VERSION: u32 = 1;
pub const MIN_FONT_SIZE: u16 = 10;
pub const MAX_FONT_SIZE: u16 = 28;
pub const DEFAULT_FONT_SIZE: u16 = 14;
pub const DEFAULT_AUTOSAVE_MS: u64 = 600;
pub const AUTOSAVE_PRESETS_MS: &[u64] = &[300, 600, 1000, 2000];
pub const MAX_BINDINGS_PER_ACTION: usize = 2;
pub const DEFAULT_DRIVE_FOLDER_NAME: &str = "gpui-notes";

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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloseAction {
    #[default]
    Tray,
    Quit,
}

impl CloseAction {
    pub const ALL: [Self; 2] = [Self::Tray, Self::Quit];

    pub fn label(self) -> &'static str {
        match self {
            Self::Tray => "Hide to tray",
            Self::Quit => "Quit",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MinimizeAction {
    #[default]
    Tray,
    Taskbar,
}

impl MinimizeAction {
    pub const ALL: [Self; 2] = [Self::Tray, Self::Taskbar];

    pub fn label(self) -> &'static str {
        match self {
            Self::Tray => "Hide to tray",
            Self::Taskbar => "Taskbar",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrayClick {
    #[default]
    Toggle,
    Show,
    DoubleClick,
}

impl TrayClick {
    pub const ALL: [Self; 3] = [Self::Toggle, Self::Show, Self::DoubleClick];

    pub fn label(self) -> &'static str {
        match self {
            Self::Toggle => "Toggle",
            Self::Show => "Show",
            Self::DoubleClick => "Double-click",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelaunchAction {
    #[default]
    Focus,
    Toggle,
}

impl RelaunchAction {
    pub const ALL: [Self; 2] = [Self::Focus, Self::Toggle];

    pub fn label(self) -> &'static str {
        match self {
            Self::Focus => "Focus",
            Self::Toggle => "Toggle",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TraySettings {
    pub tray_enabled: bool,
    pub close_action: CloseAction,
    pub minimize_action: MinimizeAction,
    pub tray_click: TrayClick,
    pub relaunch_action: RelaunchAction,
}

impl Default for TraySettings {
    fn default() -> Self {
        Self {
            tray_enabled: true,
            close_action: CloseAction::default(),
            minimize_action: MinimizeAction::default(),
            tray_click: TrayClick::default(),
            relaunch_action: RelaunchAction::default(),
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
pub struct GoogleDriveSettings {
    pub enabled: bool,
    pub folder_name: String,
    pub folder_id: Option<String>,
    pub account_email: Option<String>,
    pub mirror_dir: Option<PathBuf>,
}

impl Default for GoogleDriveSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            folder_name: DEFAULT_DRIVE_FOLDER_NAME.to_string(),
            folder_id: None,
            account_email: None,
            mirror_dir: None,
        }
    }
}

impl GoogleDriveSettings {
    /// Returns the configured mirror folder or falls back to `<config_dir>/drive-sync/<folder_name>`.
    pub fn effective_mirror_dir(&self) -> Option<PathBuf> {
        self.mirror_dir
            .as_ref()
            .filter(|dir| !dir.as_os_str().is_empty())
            .cloned()
            .or_else(|| default_drive_mirror_dir(&self.folder_name))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub version: u32,
    pub synced_folder: Option<PathBuf>,
    #[serde(default)]
    pub google_drive: GoogleDriveSettings,
    pub general: GeneralSettings,
    pub appearance: AppearanceSettings,
    pub editor: EditorSettings,
    pub tray: TraySettings,
    /// Only overrides from the built-in defaults.
    /// Absent key = use defaults; empty Vec = explicitly unbound.
    pub shortcuts: BTreeMap<String, Vec<String>>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            version: SETTINGS_VERSION,
            synced_folder: None,
            google_drive: GoogleDriveSettings::default(),
            general: GeneralSettings::default(),
            appearance: AppearanceSettings::default(),
            editor: EditorSettings::default(),
            tray: TraySettings::default(),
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
        self.google_drive.folder_name = sanitize_drive_folder_name(&self.google_drive.folder_name);
        if let Some(dir) = &self.google_drive.mirror_dir
            && dir.as_os_str().is_empty()
        {
            self.google_drive.mirror_dir = None;
        }
        self.google_drive.folder_id = clean_optional_string(self.google_drive.folder_id.take());
        self.google_drive.account_email =
            clean_optional_string(self.google_drive.account_email.take());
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

fn sanitize_drive_folder_name(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.contains(['/', '\\']) {
        DEFAULT_DRIVE_FOLDER_NAME.to_string()
    } else {
        trimmed.to_string()
    }
}

fn clean_optional_string(value: Option<String>) -> Option<String> {
    value
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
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

/// Encrypted BYOK Google Drive credentials and OAuth tokens alongside `settings.json`.
pub fn drive_credentials_path() -> Option<PathBuf> {
    Some(config_path()?.parent()?.join("drive-credentials.dat"))
}

/// Default local mirror folder for Google Drive sync: `<config_dir>\drive-sync\<folder_name>`.
pub fn default_drive_mirror_dir(folder_name: &str) -> Option<PathBuf> {
    Some(
        config_path()?
            .parent()?
            .join("drive-sync")
            .join(sanitize_drive_folder_name(folder_name)),
    )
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

const HKCU: *mut c_void = 0x8000_0001_u32 as i32 as isize as *mut c_void;
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "GpuiNotes";
const REG_SZ: u32 = 1;
const REG_EXPAND_SZ: u32 = 2;
const REG_MULTI_SZ: u32 = 7;
const RRF_RT_ANY_NOEXPAND: u32 = 0x1000_ffff;
const ERROR_FILE_NOT_FOUND: i32 = 2;
const ERROR_PATH_NOT_FOUND: i32 = 3;
const KEY_SET_VALUE: u32 = 0x0002;

#[link(name = "advapi32")]
unsafe extern "system" {
    fn RegGetValueW(
        key: *mut c_void,
        subkey: *const u16,
        value: *const u16,
        flags: u32,
        kind: *mut u32,
        data: *mut c_void,
        size: *mut u32,
    ) -> i32;
    fn RegCreateKeyExW(
        key: *mut c_void,
        subkey: *const u16,
        reserved: u32,
        class: *mut u16,
        options: u32,
        access: u32,
        security: *const c_void,
        result: *mut *mut c_void,
        disposition: *mut u32,
    ) -> i32;
    fn RegSetValueExW(
        key: *mut c_void,
        value: *const u16,
        reserved: u32,
        kind: u32,
        data: *const u8,
        size: u32,
    ) -> i32;
    fn RegDeleteKeyValueW(key: *mut c_void, subkey: *const u16, value: *const u16) -> i32;
    fn RegCloseKey(key: *mut c_void) -> i32;
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

pub fn is_startup_enabled() -> bool {
    let (key, value) = (wide(RUN_KEY), wide(RUN_VALUE));
    let mut kind = 0;
    let mut size = 0;
    // SAFETY: the names are NUL-terminated and the output pointers are writable.
    unsafe {
        if RegGetValueW(
            HKCU,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_ANY_NOEXPAND,
            &mut kind,
            std::ptr::null_mut(),
            &mut size,
        ) != 0
            || size == 0
        {
            return false;
        }
        if !matches!(kind, REG_SZ | REG_EXPAND_SZ | REG_MULTI_SZ) {
            return true;
        }
        // Allow space for terminators RegGetValueW adds to malformed strings.
        let mut data = vec![0u16; (size as usize).div_ceil(2) + 2];
        size = (data.len() * 2) as u32;
        RegGetValueW(
            HKCU,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_ANY_NOEXPAND,
            std::ptr::null_mut(),
            data.as_mut_ptr().cast(),
            &mut size,
        ) == 0
            && data[0] != 0
    }
}

pub fn set_startup_enabled(enabled: bool) -> io::Result<()> {
    let (key, value) = (wide(RUN_KEY), wide(RUN_VALUE));
    let status = if enabled {
        let exe = std::env::current_exe()?;
        let command: Vec<u16> = "\""
            .encode_utf16()
            .chain(exe.as_os_str().encode_wide())
            .chain("\" --minimized".encode_utf16())
            .chain([0])
            .collect();
        let mut run_key = std::ptr::null_mut();
        // SAFETY: the names and command buffers live through the calls. A successful
        // creation provides a handle which is closed once after the write.
        unsafe {
            let status = RegCreateKeyExW(
                HKCU,
                key.as_ptr(),
                0,
                std::ptr::null_mut(),
                0,
                KEY_SET_VALUE,
                std::ptr::null(),
                &mut run_key,
                std::ptr::null_mut(),
            );
            if status != 0 {
                return Err(io::Error::from_raw_os_error(status));
            }
            let status = RegSetValueExW(
                run_key,
                value.as_ptr(),
                0,
                REG_SZ,
                command.as_ptr().cast(),
                (command.len() * 2) as u32,
            );
            RegCloseKey(run_key);
            status
        }
    } else {
        // SAFETY: both names are NUL-terminated and live through the call.
        match unsafe { RegDeleteKeyValueW(HKCU, key.as_ptr(), value.as_ptr()) } {
            ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => 0,
            status => status,
        }
    };
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(status))
    }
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
        settings.tray.tray_enabled = false;
        settings.tray.close_action = CloseAction::Quit;
        settings.tray.minimize_action = MinimizeAction::Taskbar;
        settings.tray.tray_click = TrayClick::DoubleClick;
        settings.tray.relaunch_action = RelaunchAction::Toggle;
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
        assert_eq!(loaded.tray, settings.tray);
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
        assert_eq!(loaded.tray, TraySettings::default());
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

    #[test]
    fn google_drive_defaults_and_backward_compat() {
        let defaults = GoogleDriveSettings::default();
        assert!(!defaults.enabled);
        assert_eq!(defaults.folder_name, DEFAULT_DRIVE_FOLDER_NAME);
        assert_eq!(defaults.folder_id, None);
        assert_eq!(defaults.account_email, None);
        assert_eq!(defaults.mirror_dir, None);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(
            &path,
            r#"{
                "version": 1,
                "synced_folder": "D:\\Synced",
                "appearance": { "theme": "dark" }
            }"#,
        )
        .unwrap();

        let (loaded, warning) = load_from(&path);
        assert!(warning.is_none());
        assert_eq!(loaded.google_drive, GoogleDriveSettings::default());
        assert_eq!(loaded.synced_folder, Some(PathBuf::from(r"D:\Synced")));

        fs::write(
            &path,
            r#"{ "google_drive": { "enabled": true, "account_email": "user@example.com" } }"#,
        )
        .unwrap();
        let (partial, warning) = load_from(&path);
        assert!(warning.is_none());
        assert!(partial.google_drive.enabled);
        assert_eq!(partial.google_drive.folder_name, DEFAULT_DRIVE_FOLDER_NAME);
        assert_eq!(
            partial.google_drive.account_email.as_deref(),
            Some("user@example.com")
        );
        assert_eq!(partial.google_drive.folder_id, None);
        assert_eq!(partial.google_drive.mirror_dir, None);
    }

    #[test]
    fn google_drive_sanitize_and_paths() {
        let mut settings = Settings::default();
        settings.google_drive.enabled = true;
        settings.google_drive.folder_name = "  Work Notes  ".into();
        settings.google_drive.folder_id = Some("  abc123  ".into());
        settings.google_drive.account_email = Some("  me@example.com ".into());
        settings.google_drive.mirror_dir = Some(PathBuf::from(r"D:\DriveMirror"));
        settings.sanitize();

        assert_eq!(settings.google_drive.folder_name, "Work Notes");
        assert_eq!(settings.google_drive.folder_id.as_deref(), Some("abc123"));
        assert_eq!(
            settings.google_drive.account_email.as_deref(),
            Some("me@example.com")
        );
        assert_eq!(
            settings.google_drive.effective_mirror_dir(),
            Some(PathBuf::from(r"D:\DriveMirror"))
        );

        for bad_name in ["", "   ", "a/b", r"a\b"] {
            settings.google_drive.folder_name = bad_name.into();
            settings.google_drive.folder_id = Some("   ".into());
            settings.google_drive.account_email = Some(String::new());
            settings.google_drive.mirror_dir = Some(PathBuf::new());
            settings.sanitize();

            assert_eq!(settings.google_drive.folder_name, DEFAULT_DRIVE_FOLDER_NAME);
            assert_eq!(settings.google_drive.folder_id, None);
            assert_eq!(settings.google_drive.account_email, None);
            assert_eq!(settings.google_drive.mirror_dir, None);
        }

        if let Some(cfg) = config_path() {
            let config_dir = cfg.parent().unwrap();
            assert_eq!(
                drive_credentials_path(),
                Some(config_dir.join("drive-credentials.dat"))
            );
            assert_eq!(
                default_drive_mirror_dir("Work Notes"),
                Some(config_dir.join("drive-sync").join("Work Notes"))
            );
            assert_eq!(
                default_drive_mirror_dir("bad/name"),
                Some(config_dir.join("drive-sync").join(DEFAULT_DRIVE_FOLDER_NAME))
            );
            assert_eq!(
                settings.google_drive.effective_mirror_dir(),
                Some(config_dir.join("drive-sync").join(DEFAULT_DRIVE_FOLDER_NAME))
            );
        }
    }
}
