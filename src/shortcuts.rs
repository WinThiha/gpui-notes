//! Declarative shortcut registry, formatting, validation, conflict detection,
//! and runtime GPUI keybinding synchronization.

use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

use gpui_kit::*;

use crate::settings::{MAX_BINDINGS_PER_ACTION, Settings};

fn intern_key(s: &str) -> &'static str {
    static POOL: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    let pool = POOL.get_or_init(|| Mutex::new(HashSet::new()));
    let mut guard = pool.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&existing) = guard.get(s) {
        return existing;
    }
    let leaked: &'static str = Box::leak(s.to_string().into_boxed_str());
    guard.insert(leaked);
    leaked
}

/// Check that every whitespace-separated stroke parses cleanly with GPUI so
/// hand-edited invalid entries in `settings.json` cannot panic `KeyBinding::new`.
pub fn is_valid_gpui_binding(binding: &str) -> bool {
    let strokes: Vec<String> = binding.split_whitespace().map(str::to_string).collect();
    if validate_sequence(&strokes).is_err() {
        return false;
    }
    strokes
        .iter()
        .all(|stroke| Keystroke::parse(intern_key(stroke)).is_ok())
}

/// Key context of the note editor, so line commands only apply there.
pub const EDITOR_KEYS: &str = "NoteEditor > Input";

actions!(
    notes,
    [
        OpenSettings,
        OpenTasks,
        QuickOpen,
        NewNote,
        NewFolder,
        ImportFiles,
        TogglePreview,
        GoToLine,
        SaveNow,
        CloseNote,
        QuitApp,
        ToggleSidebar,
        ToggleList,
        ToggleZen,
        ToggleFullscreen,
        OverlayUp,
        OverlayDown,
        OverlayClose,
        MoveLinesUp,
        MoveLinesDown,
        CopyLinesUp,
        CopyLinesDown,
        DeleteLines,
        SelectLines,
        InsertLineBelow,
        InsertLineAbove,
        SelectNext,
    ]
);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShortcutCategory {
    Navigation,
    NotesAndFiles,
    View,
    Editor,
}

impl ShortcutCategory {
    pub const ALL: [Self; 4] = [
        Self::Navigation,
        Self::NotesAndFiles,
        Self::View,
        Self::Editor,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Navigation => "Navigation",
            Self::NotesAndFiles => "Notes & Files",
            Self::View => "View",
            Self::Editor => "Editor",
        }
    }
}

pub struct ShortcutSpec {
    pub id: &'static str,
    pub label: &'static str,
    pub category: ShortcutCategory,
    pub context: Option<&'static str>,
    pub defaults: &'static [&'static str],
    pub action_name: fn() -> &'static str,
    pub build_binding: fn(&'static str, Option<&'static str>) -> KeyBinding,
}

pub struct BuiltinShortcut {
    pub label: &'static str,
    pub keys: &'static str,
    pub scope: &'static str,
}

pub const BUILTIN_SHORTCUTS: &[BuiltinShortcut] = &[
    BuiltinShortcut { label: "Find in note", keys: "Ctrl+F", scope: "Editor" },
    BuiltinShortcut { label: "Replace in note", keys: "Ctrl+H", scope: "Editor" },
    BuiltinShortcut { label: "Undo", keys: "Ctrl+Z", scope: "Editor" },
    BuiltinShortcut { label: "Redo", keys: "Ctrl+Y / Ctrl+Shift+Z", scope: "Editor" },
    BuiltinShortcut { label: "Add cursor above / below", keys: "Ctrl+Alt+↑ / ↓", scope: "Editor" },
    BuiltinShortcut { label: "Select task", keys: "↑ / ↓", scope: "Tasks" },
    BuiltinShortcut { label: "Reorder open task", keys: "Alt+↑ / ↓", scope: "Tasks" },
    BuiltinShortcut { label: "Toggle / open selected task", keys: "Space / Enter", scope: "Tasks" },
];

pub const SHORTCUTS: &[ShortcutSpec] = &[
    // Navigation
    ShortcutSpec {
        id: "open_settings",
        label: "Open settings",
        category: ShortcutCategory::Navigation,
        context: None,
        defaults: &["ctrl-,"],
        action_name: || OpenSettings.name(),
        build_binding: |k, ctx| KeyBinding::new(k, OpenSettings, ctx),
    },
    ShortcutSpec {
        id: "quick_open",
        label: "Find note by title or text",
        category: ShortcutCategory::Navigation,
        context: None,
        defaults: &["ctrl-p", "ctrl-shift-f"],
        action_name: || QuickOpen.name(),
        build_binding: |k, ctx| KeyBinding::new(k, QuickOpen, ctx),
    },
    ShortcutSpec {
        id: "open_tasks",
        label: "Open tasks",
        category: ShortcutCategory::Navigation,
        context: None,
        defaults: &[],
        action_name: || OpenTasks.name(),
        build_binding: |k, ctx| KeyBinding::new(k, OpenTasks, ctx),
    },
    ShortcutSpec {
        id: "go_to_line",
        label: "Go to line",
        category: ShortcutCategory::Navigation,
        context: None,
        defaults: &["ctrl-g"],
        action_name: || GoToLine.name(),
        build_binding: |k, ctx| KeyBinding::new(k, GoToLine, ctx),
    },
    // Notes & Files
    ShortcutSpec {
        id: "new_note",
        label: "New note",
        category: ShortcutCategory::NotesAndFiles,
        context: None,
        defaults: &["ctrl-n"],
        action_name: || NewNote.name(),
        build_binding: |k, ctx| KeyBinding::new(k, NewNote, ctx),
    },
    ShortcutSpec {
        id: "new_folder",
        label: "New folder",
        category: ShortcutCategory::NotesAndFiles,
        context: None,
        defaults: &["ctrl-shift-n"],
        action_name: || NewFolder.name(),
        build_binding: |k, ctx| KeyBinding::new(k, NewFolder, ctx),
    },
    ShortcutSpec {
        id: "import_files",
        label: "Import .md / .txt files",
        category: ShortcutCategory::NotesAndFiles,
        context: None,
        defaults: &["ctrl-o"],
        action_name: || ImportFiles.name(),
        build_binding: |k, ctx| KeyBinding::new(k, ImportFiles, ctx),
    },
    ShortcutSpec {
        id: "save_now",
        label: "Save now",
        category: ShortcutCategory::NotesAndFiles,
        context: None,
        defaults: &["ctrl-s"],
        action_name: || SaveNow.name(),
        build_binding: |k, ctx| KeyBinding::new(k, SaveNow, ctx),
    },
    ShortcutSpec {
        id: "close_note",
        label: "Close note",
        category: ShortcutCategory::NotesAndFiles,
        context: None,
        defaults: &["ctrl-w"],
        action_name: || CloseNote.name(),
        build_binding: |k, ctx| KeyBinding::new(k, CloseNote, ctx),
    },
    ShortcutSpec {
        id: "quit_app",
        label: "Quit app",
        category: ShortcutCategory::NotesAndFiles,
        context: None,
        defaults: &["ctrl-q"],
        action_name: || QuitApp.name(),
        build_binding: |k, ctx| KeyBinding::new(k, QuitApp, ctx),
    },
    // View
    ShortcutSpec {
        id: "toggle_sidebar",
        label: "Show or hide folders panel",
        category: ShortcutCategory::View,
        context: None,
        defaults: &["ctrl-b"],
        action_name: || ToggleSidebar.name(),
        build_binding: |k, ctx| KeyBinding::new(k, ToggleSidebar, ctx),
    },
    ShortcutSpec {
        id: "toggle_list",
        label: "Show or hide note list",
        category: ShortcutCategory::View,
        context: None,
        defaults: &["ctrl-alt-b"],
        action_name: || ToggleList.name(),
        build_binding: |k, ctx| KeyBinding::new(k, ToggleList, ctx),
    },
    ShortcutSpec {
        id: "toggle_preview",
        label: "Toggle Markdown preview",
        category: ShortcutCategory::View,
        context: None,
        defaults: &["ctrl-shift-v"],
        action_name: || TogglePreview.name(),
        build_binding: |k, ctx| KeyBinding::new(k, TogglePreview, ctx),
    },
    ShortcutSpec {
        id: "toggle_zen",
        label: "Toggle Zen mode",
        category: ShortcutCategory::View,
        context: None,
        defaults: &["ctrl-k z"],
        action_name: || ToggleZen.name(),
        build_binding: |k, ctx| KeyBinding::new(k, ToggleZen, ctx),
    },
    ShortcutSpec {
        id: "toggle_fullscreen",
        label: "Toggle fullscreen",
        category: ShortcutCategory::View,
        context: None,
        defaults: &["f11"],
        action_name: || ToggleFullscreen.name(),
        build_binding: |k, ctx| KeyBinding::new(k, ToggleFullscreen, ctx),
    },
    // Editor
    ShortcutSpec {
        id: "move_lines_up",
        label: "Move line up",
        category: ShortcutCategory::Editor,
        context: Some(EDITOR_KEYS),
        defaults: &["alt-up"],
        action_name: || MoveLinesUp.name(),
        build_binding: |k, ctx| KeyBinding::new(k, MoveLinesUp, ctx),
    },
    ShortcutSpec {
        id: "move_lines_down",
        label: "Move line down",
        category: ShortcutCategory::Editor,
        context: Some(EDITOR_KEYS),
        defaults: &["alt-down"],
        action_name: || MoveLinesDown.name(),
        build_binding: |k, ctx| KeyBinding::new(k, MoveLinesDown, ctx),
    },
    ShortcutSpec {
        id: "copy_lines_up",
        label: "Copy line up",
        category: ShortcutCategory::Editor,
        context: Some(EDITOR_KEYS),
        defaults: &["alt-shift-up"],
        action_name: || CopyLinesUp.name(),
        build_binding: |k, ctx| KeyBinding::new(k, CopyLinesUp, ctx),
    },
    ShortcutSpec {
        id: "copy_lines_down",
        label: "Copy line down",
        category: ShortcutCategory::Editor,
        context: Some(EDITOR_KEYS),
        defaults: &["alt-shift-down"],
        action_name: || CopyLinesDown.name(),
        build_binding: |k, ctx| KeyBinding::new(k, CopyLinesDown, ctx),
    },
    ShortcutSpec {
        id: "delete_lines",
        label: "Delete line",
        category: ShortcutCategory::Editor,
        context: Some(EDITOR_KEYS),
        defaults: &["ctrl-shift-k"],
        action_name: || DeleteLines.name(),
        build_binding: |k, ctx| KeyBinding::new(k, DeleteLines, ctx),
    },
    ShortcutSpec {
        id: "select_lines",
        label: "Select line",
        category: ShortcutCategory::Editor,
        context: Some(EDITOR_KEYS),
        defaults: &["ctrl-l"],
        action_name: || SelectLines.name(),
        build_binding: |k, ctx| KeyBinding::new(k, SelectLines, ctx),
    },
    ShortcutSpec {
        id: "insert_line_below",
        label: "Insert line below",
        category: ShortcutCategory::Editor,
        context: Some(EDITOR_KEYS),
        defaults: &["ctrl-enter"],
        action_name: || InsertLineBelow.name(),
        build_binding: |k, ctx| KeyBinding::new(k, InsertLineBelow, ctx),
    },
    ShortcutSpec {
        id: "insert_line_above",
        label: "Insert line above",
        category: ShortcutCategory::Editor,
        context: Some(EDITOR_KEYS),
        defaults: &["ctrl-shift-enter"],
        action_name: || InsertLineAbove.name(),
        build_binding: |k, ctx| KeyBinding::new(k, InsertLineAbove, ctx),
    },
    ShortcutSpec {
        id: "select_next",
        label: "Select word / add next occurrence",
        category: ShortcutCategory::Editor,
        context: Some(EDITOR_KEYS),
        defaults: &["ctrl-d"],
        action_name: || SelectNext.name(),
        build_binding: |k, ctx| KeyBinding::new(k, SelectNext, ctx),
    },
];

pub fn spec_by_id(id: &str) -> Option<&'static ShortcutSpec> {
    SHORTCUTS.iter().find(|spec| spec.id == id)
}

/// Canonicalize a single stroke to lowercase with modifiers in fixed order:
/// `ctrl` -> `alt` -> `shift` -> `cmd`.
fn canonicalize_stroke(stroke: &str) -> String {
    let lower = stroke.trim().to_lowercase();
    let mut ctrl = false;
    let mut alt = false;
    let mut shift = false;
    let mut cmd = false;
    let mut rest = lower.as_str();
    loop {
        if let Some(after) = rest.strip_prefix("ctrl-").or_else(|| rest.strip_prefix("control-")) {
            ctrl = true;
            rest = after;
        } else if let Some(after) = rest.strip_prefix("alt-") {
            alt = true;
            rest = after;
        } else if let Some(after) = rest.strip_prefix("shift-") {
            shift = true;
            rest = after;
        } else if let Some(after) = rest
            .strip_prefix("cmd-")
            .or_else(|| rest.strip_prefix("win-"))
            .or_else(|| rest.strip_prefix("super-"))
        {
            cmd = true;
            rest = after;
        } else {
            break;
        }
    }
    let mut parts: Vec<&str> = Vec::new();
    if ctrl {
        parts.push("ctrl");
    }
    if alt {
        parts.push("alt");
    }
    if shift {
        parts.push("shift");
    }
    if cmd {
        parts.push("cmd");
    }
    parts.push(rest);
    parts.join("-")
}

/// Canonicalize a 1- or 2-stroke binding string so modifier order and whitespace
/// are identical across defaults, recorded input, and hand-edited JSON.
pub fn canonicalize_binding(binding: &str) -> String {
    binding
        .split_whitespace()
        .map(canonicalize_stroke)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Active bindings for `action_id` (override if present, else defaults), canonicalized.
pub fn active_bindings(settings: &Settings, action_id: &str) -> Vec<String> {
    if let Some(custom) = settings.shortcuts.get(action_id) {
        return custom.iter().map(|s| canonicalize_binding(s)).collect();
    }
    spec_by_id(action_id)
        .map(|spec| {
            spec.defaults
                .iter()
                .map(|s| canonicalize_binding(s))
                .collect()
        })
        .unwrap_or_default()
}

pub fn is_customized(settings: &Settings, action_id: &str) -> bool {
    let Some(spec) = spec_by_id(action_id) else {
        return false;
    };
    let Some(custom) = settings.shortcuts.get(action_id) else {
        return false;
    };
    let custom_canon: Vec<String> = custom.iter().map(|s| canonicalize_binding(s)).collect();
    let defaults: Vec<String> = spec
        .defaults
        .iter()
        .map(|s| canonicalize_binding(s))
        .collect();
    custom_canon != defaults
}

/// Primary shortcut formatted for tooltips, e.g. `Some("Ctrl+N")`.
pub fn primary_hint(settings: &Settings, action_id: &str) -> Option<String> {
    active_bindings(settings, action_id)
        .first()
        .map(|b| format_binding(b))
}

/// Format `"Action"` or `"Action (Ctrl+N)"` depending on whether a shortcut is bound.
pub fn tooltip_with_shortcut(settings: &Settings, label: &str, action_id: &str) -> String {
    match primary_hint(settings, action_id) {
        Some(hint) => format!("{label} ({hint})"),
        None => label.to_string(),
    }
}

/// Update one binding slot (or append if `slot` is `None`) in `settings`.
/// Automatically prunes the override entry if it matches the defaults again.
pub fn set_binding(
    settings: &mut Settings,
    action_id: &str,
    slot: Option<usize>,
    new_binding: Option<String>,
) {
    let Some(spec) = spec_by_id(action_id) else {
        return;
    };
    let mut current = active_bindings(settings, action_id);
    let new_binding = new_binding.map(|b| canonicalize_binding(&b));
    match (slot, new_binding) {
        (Some(idx), Some(binding)) => {
            if idx < current.len() {
                current[idx] = binding;
            } else if current.len() < MAX_BINDINGS_PER_ACTION {
                current.push(binding);
            }
        }
        (Some(idx), None) => {
            if idx < current.len() {
                current.remove(idx);
            }
        }
        (None, Some(binding)) => {
            if !current.contains(&binding) && current.len() < MAX_BINDINGS_PER_ACTION {
                current.push(binding);
            }
        }
        (None, None) => {}
    }

    // Deduplicate while preserving order.
    let mut deduped = Vec::new();
    for b in current {
        if !deduped.contains(&b) {
            deduped.push(b);
        }
    }

    let defaults: Vec<String> = spec
        .defaults
        .iter()
        .map(|s| canonicalize_binding(s))
        .collect();
    if deduped == defaults {
        settings.shortcuts.remove(action_id);
    } else {
        settings.shortcuts.insert(action_id.to_string(), deduped);
    }
}

/// Remove a specific binding string from `action_id` (used when resolving a conflict by replacing).
pub fn remove_binding(settings: &mut Settings, action_id: &str, binding: &str) {
    let target = canonicalize_binding(binding);
    let current = active_bindings(settings, action_id);
    if let Some(idx) = current.iter().position(|b| b == &target) {
        set_binding(settings, action_id, Some(idx), None);
    }
}

/// Reset `action_id` to its defaults and clear any conflicting bindings on other
/// actions so restoring defaults cannot leave silent duplicates or chord collisions.
pub fn reset_shortcut(settings: &mut Settings, action_id: &str) {
    if let Some(spec) = spec_by_id(action_id) {
        for default_binding in spec.defaults {
            let conflicts = find_conflicts(settings, action_id, None, default_binding);
            for conflict in conflicts {
                if conflict.action_id != action_id {
                    remove_binding(settings, conflict.action_id, &conflict.binding);
                }
            }
        }
    }
    settings.shortcuts.remove(action_id);
}

pub fn reset_all_shortcuts(settings: &mut Settings) {
    settings.shortcuts.clear();
}

/// Convert a GPUI `Keystroke` into a canonical single-stroke binding string,
/// returning `None` for modifier-only presses.
pub fn keystroke_to_stroke(ks: &Keystroke) -> Option<String> {
    let key = ks.key.trim().to_lowercase();
    if key.is_empty()
        || matches!(
            key.as_str(),
            "control" | "ctrl" | "shift" | "alt" | "platform" | "super" | "meta" | "win" | "capslock"
        )
    {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    if ks.modifiers.control {
        parts.push("ctrl");
    }
    if ks.modifiers.alt {
        parts.push("alt");
    }
    if ks.modifiers.shift {
        parts.push("shift");
    }
    if ks.modifiers.platform {
        parts.push("cmd");
    }
    parts.push(&key);
    Some(parts.join("-"))
}

fn is_function_key(key: &str) -> bool {
    key.strip_prefix('f')
        .and_then(|n| n.parse::<u8>().ok())
        .is_some_and(|n| (1..=12).contains(&n))
}

fn stroke_has_command_modifier(stroke: &str) -> bool {
    stroke
        .split('-')
        .take_while(|_| true)
        .any(|part| matches!(part, "ctrl" | "alt" | "cmd" | "win"))
}

/// Validate a 1- or 2-keystroke sequence and return its canonical binding string.
pub fn validate_sequence(strokes: &[String]) -> Result<String, &'static str> {
    if strokes.is_empty() || strokes.len() > 2 {
        return Err("Press a key combination (up to 2 keystrokes for a chord).");
    }
    let first = canonicalize_stroke(&strokes[0]);
    let first_key = first.rsplit('-').next().unwrap_or("");
    if !stroke_has_command_modifier(&first) && !is_function_key(first_key) {
        return Err("Include Ctrl or Alt (or use a function key F1–F12).");
    }
    if strokes.len() == 2 {
        let second = canonicalize_stroke(&strokes[1]);
        if second.is_empty() {
            return Err("Invalid second keystroke.");
        }
        Ok(format!("{first} {second}"))
    } else {
        Ok(first)
    }
}

/// Format a canonical binding string like `"ctrl-shift-v"` or `"ctrl-k z"` for display.
pub fn format_binding(binding: &str) -> String {
    canonicalize_binding(binding)
        .split_whitespace()
        .map(format_stroke)
        .collect::<Vec<_>>()
        .join(" ")
}

fn format_stroke(stroke: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    // Handle keys like "ctrl--" (Ctrl + minus) by splitting carefully.
    let mut rest = stroke;
    loop {
        if let Some(after) = rest.strip_prefix("ctrl-") {
            parts.push("Ctrl".to_string());
            rest = after;
        } else if let Some(after) = rest.strip_prefix("alt-") {
            parts.push("Alt".to_string());
            rest = after;
        } else if let Some(after) = rest.strip_prefix("shift-") {
            parts.push("Shift".to_string());
            rest = after;
        } else if let Some(after) = rest.strip_prefix("cmd-").or_else(|| rest.strip_prefix("win-")) {
            parts.push("Win".to_string());
            rest = after;
        } else {
            parts.push(format_key_name(rest));
            break;
        }
    }
    parts.join("+")
}

fn format_key_name(key: &str) -> String {
    match key {
        "up" => "↑".to_string(),
        "down" => "↓".to_string(),
        "left" => "←".to_string(),
        "right" => "→".to_string(),
        "enter" => "Enter".to_string(),
        "escape" => "Esc".to_string(),
        "backspace" => "Backspace".to_string(),
        "delete" => "Del".to_string(),
        "tab" => "Tab".to_string(),
        "space" => "Space".to_string(),
        "home" => "Home".to_string(),
        "end" => "End".to_string(),
        "pageup" => "PgUp".to_string(),
        "pagedown" => "PgDn".to_string(),
        other if is_function_key(other) => other.to_ascii_uppercase(),
        other if other.len() == 1 => other.to_ascii_uppercase(),
        other => other.to_string(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShortcutConflict {
    pub action_id: &'static str,
    pub action_label: &'static str,
    pub binding: String,
    pub is_prefix_collision: bool,
}

fn contexts_overlap(a: Option<&str>, b: Option<&str>) -> bool {
    a.is_none() || b.is_none() || a == b
}

fn bindings_collide(a: &str, b: &str) -> Option<bool> {
    let a = canonicalize_binding(a);
    let b = canonicalize_binding(b);
    if a == b {
        return Some(false);
    }
    let a_parts: Vec<&str> = a.split_whitespace().collect();
    let b_parts: Vec<&str> = b.split_whitespace().collect();
    if a_parts.len() != b_parts.len() && a_parts.first() == b_parts.first() {
        return Some(true);
    }
    None
}

/// Find all conflicting bindings (exact or chord-prefix collisions) across all
/// actions, including other slots on `target_action_id` itself.
pub fn find_conflicts(
    settings: &Settings,
    target_action_id: &str,
    target_slot: Option<usize>,
    candidate: &str,
) -> Vec<ShortcutConflict> {
    let Some(target_ctx) = spec_by_id(target_action_id).map(|s| s.context) else {
        return Vec::new();
    };
    let mut conflicts = Vec::new();
    for spec in SHORTCUTS {
        if !contexts_overlap(target_ctx, spec.context) {
            continue;
        }
        for (slot, existing) in active_bindings(settings, spec.id).into_iter().enumerate() {
            if spec.id == target_action_id && target_slot == Some(slot) {
                continue;
            }
            if let Some(is_prefix_collision) = bindings_collide(candidate, &existing) {
                conflicts.push(ShortcutConflict {
                    action_id: spec.id,
                    action_label: spec.label,
                    binding: existing,
                    is_prefix_collision,
                });
            }
        }
    }
    conflicts
}

/// Tracks `(key, context, action_name)` bindings owned by `NotesApp` so updates
/// can unbind only our own removed actions with `Unbind(action_name)` without
/// suppressing `gpui-kit` or fixed built-in shortcuts.
#[derive(Default)]
pub struct KeymapTracker {
    bound: HashSet<(String, Option<&'static str>, &'static str)>,
}

impl KeymapTracker {
    pub fn apply(&mut self, settings: &Settings, cx: &mut App) {
        let mut next_bound: HashSet<(String, Option<&'static str>, &'static str)> = HashSet::new();
        let mut bindings: Vec<KeyBinding> = Vec::new();

        for spec in SHORTCUTS {
            let action_name = (spec.action_name)();
            for key in active_bindings(settings, spec.id) {
                if !is_valid_gpui_binding(&key) {
                    continue;
                }
                next_bound.insert((key.clone(), spec.context, action_name));
                bindings.push((spec.build_binding)(intern_key(&key), spec.context));
            }
        }

        // Unbind only our own previously bound actions that are no longer active.
        let mut to_unbind: Vec<KeyBinding> = Vec::new();
        for (old_key, old_ctx, old_action) in &self.bound {
            if !next_bound.contains(&(old_key.clone(), *old_ctx, *old_action)) {
                to_unbind.push(KeyBinding::new(
                    intern_key(old_key),
                    Unbind((*old_action).into()),
                    *old_ctx,
                ));
            }
        }

        if !to_unbind.is_empty() {
            cx.bind_keys(to_unbind);
        }
        if !bindings.is_empty() {
            cx.bind_keys(bindings);
        }
        self.bound = next_bound;
    }
}

/// Bind fixed internal keys (overlay navigation and Ctrl+Shift+Z redo) once at startup.
pub fn bind_fixed_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("up", OverlayUp, Some("Overlay > Input")),
        KeyBinding::new("down", OverlayDown, Some("Overlay > Input")),
        KeyBinding::new("escape", OverlayClose, Some("Overlay > Input")),
        KeyBinding::new("ctrl-shift-z", gpui_kit::component::input::Redo, Some("Input")),
    ]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[core::prelude::v1::test]
    fn validates_single_and_chord_sequences() {
        assert_eq!(validate_sequence(&["ctrl-p".into()]).unwrap(), "ctrl-p");
        assert_eq!(validate_sequence(&["f11".into()]).unwrap(), "f11");
        assert_eq!(
            validate_sequence(&["ctrl-k".into(), "z".into()]).unwrap(),
            "ctrl-k z"
        );
        assert_eq!(
            validate_sequence(&["shift-alt-up".into()]).unwrap(),
            "alt-shift-up"
        );
        assert!(validate_sequence(&["a".into()]).is_err());
        assert!(validate_sequence(&["shift-a".into()]).is_err());
        assert!(validate_sequence(&[]).is_err());
    }

    #[core::prelude::v1::test]
    fn formats_bindings_for_display() {
        assert_eq!(format_binding("ctrl-shift-v"), "Ctrl+Shift+V");
        assert_eq!(format_binding("ctrl-k z"), "Ctrl+K Z");
        assert_eq!(format_binding("alt-up"), "Alt+↑");
        assert_eq!(format_binding("shift-alt-up"), "Alt+Shift+↑");
        assert_eq!(format_binding("f11"), "F11");
        assert_eq!(format_binding("ctrl-,"), "Ctrl+,");
    }

    #[core::prelude::v1::test]
    fn detects_exact_multiple_prefix_and_self_conflicts() {
        let mut settings = Settings::default();

        // Exact conflict with NewNote (ctrl-n).
        let conflicts = find_conflicts(&settings, "quick_open", Some(0), "ctrl-n");
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].action_id, "new_note");
        assert!(!conflicts[0].is_prefix_collision);

        // Multiple chord prefix collisions (ctrl-k z on toggle_zen + ctrl-k a on open_tasks).
        set_binding(&mut settings, "open_tasks", None, Some("ctrl-k a".into()));
        let prefix_conflicts = find_conflicts(&settings, "quick_open", Some(0), "ctrl-k");
        assert_eq!(prefix_conflicts.len(), 2);
        assert!(prefix_conflicts.iter().all(|c| c.is_prefix_collision));

        // Self-collision: adding ctrl-k as 2nd slot on toggle_zen (which has ctrl-k z,
        // plus open_tasks still has ctrl-k a).
        let self_conflicts = find_conflicts(&settings, "toggle_zen", None, "ctrl-k");
        assert_eq!(self_conflicts.len(), 2);
        assert!(self_conflicts
            .iter()
            .any(|c| c.action_id == "toggle_zen" && c.is_prefix_collision));

        // Modifier-order canonicalization matches copy_lines_up default.
        let mod_conflicts = find_conflicts(&settings, "move_lines_up", Some(0), "shift-alt-up");
        assert_eq!(mod_conflicts.len(), 1);
        assert_eq!(mod_conflicts[0].action_id, "copy_lines_up");

        // No conflict on unused key.
        assert!(find_conflicts(&settings, "open_tasks", None, "ctrl-shift-t").is_empty());
    }

    #[core::prelude::v1::test]
    fn set_binding_prunes_override_when_back_to_default() {
        let mut settings = Settings::default();
        set_binding(&mut settings, "copy_lines_up", Some(0), Some("ctrl-alt-u".into()));
        assert!(is_customized(&settings, "copy_lines_up"));
        set_binding(&mut settings, "copy_lines_up", Some(0), Some("shift-alt-up".into()));
        assert!(!is_customized(&settings, "copy_lines_up"));
        assert!(!settings.shortcuts.contains_key("copy_lines_up"));
    }

    #[core::prelude::v1::test]
    fn reset_shortcut_clears_conflicts_on_other_actions() {
        let mut settings = Settings::default();
        // Reassign ctrl-n from new_note to open_tasks.
        remove_binding(&mut settings, "new_note", "ctrl-n");
        set_binding(&mut settings, "open_tasks", None, Some("ctrl-n".into()));

        // Resetting new_note restores ctrl-n and removes ctrl-n from open_tasks.
        reset_shortcut(&mut settings, "new_note");
        assert_eq!(active_bindings(&settings, "new_note"), vec!["ctrl-n"]);
        assert!(active_bindings(&settings, "open_tasks").is_empty());
    }
}
