#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod edit;
mod settings;
mod settings_ui;
mod shortcuts;
#[expect(dead_code, reason = "the legacy title-only activation helper is kept for compatibility")]
mod single;
mod tray;
mod updater;
mod watcher;

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{
    Editor, EditorState, Input, InputEvent, InputState, Position, RopeExt,
};
use gpui_kit::component::menu::{ContextMenuExt, PopupMenu, PopupMenuItem};
use gpui_kit::component::text::{TextView, TextViewState};
use gpui_kit::component::{
    ActiveTheme, Icon, Selectable, Sizable, Theme, ThemeMode, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;
use notes::{store, tasks};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use edit::Edit;
use settings::{CloseAction, RelaunchAction, Settings, ThemePreference, TraySettings};
use settings_ui::{SettingsTab, ShortcutRecorder};
use shortcuts::*;
use store::{Note, SearchHit, Store, is_revision_conflict};
use tasks::{NoteTask, SimpleDate, TaskStatus};
use tray::{TrayCommand, TrayCommands, TrayHandle, WindowController};
use updater::{CheckOutcome, UpdateInfo};
use watcher::VaultWatcher;

// Folder icons and the like that the default icon set does not embed.
gpui_kit::assets::icon_assets!(
    ExtraIcons,
    [FolderPlus, FilePlus, Import, Hash, Trash, FolderInput, CopyPlus, Pencil]
);

/// The bundled icons plus `ExtraIcons`.
struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<std::borrow::Cow<'static, [u8]>>> {
        if let Some(bytes) = ExtraIcons.load(path)? {
            return Ok(Some(bytes));
        }
        gpui_kit::assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut paths = gpui_kit::assets::Assets.list(path)?;
        paths.extend(ExtraIcons.list(path)?);
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}

const OVERLAY_ROWS: usize = 12;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Workspace {
    Notes,
    Tasks,
    Settings,
}

#[derive(Clone, PartialEq)]
enum Filter {
    All,
    Folder(String),
    Tag(String),
}

#[derive(Clone, Copy, PartialEq)]
enum Overlay {
    None,
    Switcher,
    NewFolder,
    GoToLine,
    /// Folder pickers for moving / copying `overlay_note`.
    MoveTo,
    CopyTo,
    /// Asks for a new name for `overlay_folder`.
    RenameFolder,
}

/// A note row being dragged from the list.
struct DraggedNote {
    path: PathBuf,
    title: SharedString,
}

/// A folder row being dragged in the sidebar.
struct DraggedFolder {
    folder: String,
    name: SharedString,
}

/// The small label that follows the cursor while dragging.
struct DragPreview(SharedString);

#[derive(Clone)]
struct TaskTarget {
    path: PathBuf,
    revision: Arc<[u8]>,
    marker: Range<usize>,
}

impl TaskTarget {
    fn new(note: &Note, marker: Range<usize>) -> Self {
        Self {
            path: note.path.clone(),
            revision: note.revision.clone(),
            marker,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
enum TaskView {
    List(PathBuf),
    AllOpen,
    Completed,
    Dropped,
}

impl TaskView {
    fn includes(&self, task: &NoteTask) -> bool {
        match self {
            Self::List(_) | Self::AllOpen => task.is_open(),
            Self::Completed => task.is_done(),
            Self::Dropped => task.is_dropped(),
        }
    }

    fn can_reorder(&self) -> bool {
        matches!(self, Self::List(_) | Self::AllOpen)
    }

    fn title(&self) -> &'static str {
        match self {
            Self::List(_) => "Task list",
            Self::AllOpen => "All Open",
            Self::Completed => "Completed",
            Self::Dropped => "Dropped",
        }
    }
}

enum TaskEditorReturn {
    List,
    Task(TaskSelection),
}

#[derive(Clone, Copy)]
enum TaskChange {
    Status(TaskStatus),
}

struct TaskSelection {
    source: String,
    line: Range<usize>,
    unique_line: bool,
}

impl TaskSelection {
    fn find(&self, note: &Note) -> Option<usize> {
        let line = &self.source[self.line.clone()];
        let matches_line = |task: &NoteTask| note.content[task.line.clone()] == *line;
        let marker_at = |start| {
            note.tasks
                .iter()
                .find(|task| task.line.start == start && matches_line(task))
                .map(|task| task.marker.start)
        };
        let prefix = &self.source[..self.line.end];
        let suffix = &self.source[self.line.start..];
        let from_prefix = note.content.strip_prefix(prefix).and_then(|_| marker_at(self.line.start));
        let from_suffix = note.content
            .strip_suffix(suffix)
            .and_then(|before| marker_at(before.len()));
        match (from_prefix, from_suffix) {
            (Some(prefix), Some(suffix)) if prefix != suffix => return None,
            (Some(marker), _) | (_, Some(marker)) => return Some(marker),
            (None, None) => {}
        }

        // An edit confined to this line can change its label or checkbox.
        if let Some(replacement) = note.content
            .strip_prefix(&self.source[..self.line.start])
            .and_then(|rest| rest.strip_suffix(&self.source[self.line.end..]))
        {
            let line = self.line.start..self.line.start + replacement.len();
            if let Some(task) = note.tasks.iter().find(|task| task.line == line) {
                return Some(task.marker.start);
            }
        }

        if self.unique_line {
            let mut matches = note.tasks.iter().filter(|task| matches_line(task));
            let first = matches.next()?;
            if matches.next().is_none() {
                return Some(first.marker.start);
            }
        }
        None
    }
}

struct Preview {
    state: Entity<TextViewState>,
    source: String,
}

pub(crate) struct Desktop {
    pub(crate) no_tray: bool,
    allow_quit: bool,
    instance_guard: single::InstanceGuard,
    tray: TrayHandle,
    controller: Arc<WindowController>,
}

enum TrayWindowAction {
    Hide,
    Show,
    Quit,
    None,
}

impl Render for DragPreview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .px_3()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(theme.border)
            .bg(theme.popover)
            .text_color(theme.foreground)
            .text_sm()
            .child(self.0.clone())
    }
}

#[derive(Clone, Debug)]
enum UpdateState {
    Idle,
    Checking,
    UpToDate,
    Available(UpdateInfo),
    Installing(String),
    Error(String),
}

pub(crate) struct NotesApp {
    store: Store,
    pub(crate) notes_arg: Option<PathBuf>,
    pub(crate) settings: Settings,
    pub(crate) settings_path: Option<PathBuf>,
    keymap: KeymapTracker,
    pub(crate) settings_tab: SettingsTab,
    pub(crate) shortcut_filter: Entity<InputState>,
    pub(crate) recorder: Option<ShortcutRecorder>,
    pub(crate) recorder_focus: FocusHandle,

    update_state: UpdateState,
    update_task: Option<Task<()>>,
    filter: Filter,
    folders: Vec<String>,
    tags: Vec<(String, usize)>,
    hits: Vec<SearchHit>,
    current: Option<PathBuf>,
    loaded_revision: Option<Arc<[u8]>>,
    external_conflict: Option<PathBuf>,
    dirty: bool,
    save_task: Option<Task<()>>,
    synced_available: bool,
    vault_watcher: Option<(Task<()>, VaultWatcher)>,
    reload_task: Option<Task<()>>,
    reload_pending: bool,
    status: SharedString,
    pub(crate) desktop: Desktop,
    _tray_commands: Task<()>,

    pub(crate) show_sidebar: bool,
    pub(crate) show_list: bool,
    /// Only the text: hides both panels and the note header.
    zen: bool,
    /// Show the rendered Markdown instead of the editor.
    preview: Option<Preview>,
    workspace: Workspace,
    return_to_tasks: Option<TaskEditorReturn>,
    task_view: TaskView,
    confirm_clear_dropped: bool,
    task_selection: Option<usize>,
    tasks_focus: FocusHandle,
    task_input: Entity<InputState>,
    task_edit_input: Entity<InputState>,
    task_edit: Option<(TaskTarget, String)>,
    tasks_scroll: ScrollHandle,

    search: Entity<InputState>,
    title: Entity<InputState>,
    editor: Entity<EditorState>,
    editor_sub: Subscription,

    overlay: Overlay,
    overlay_input: Entity<InputState>,
    /// Note indices for the switcher, indices into `folder_choices` for the pickers.
    overlay_items: Vec<usize>,
    /// The matching line of each switcher row; empty for a title match.
    overlay_snips: Vec<String>,
    overlay_sel: usize,
    /// "" (the top level) followed by every folder.
    folder_choices: Vec<String>,
    overlay_note: Option<PathBuf>,
    overlay_folder: String,

    _subs: Vec<Subscription>,
}

impl NotesApp {
    #[allow(clippy::too_many_arguments)]
    fn new(
        store: Store,
        notes_arg: Option<PathBuf>,
        settings: Settings,
        settings_path: Option<PathBuf>,
        settings_warning: Option<String>,
        keymap: KeymapTracker,
        desktop: Desktop,
        commands: Arc<TrayCommands>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search =
            cx.new(|cx| InputState::new(window, cx).placeholder("Filter this list…"));
        let title = cx.new(|cx| InputState::new(window, cx).placeholder("Title"));
        let soft_wrap = settings.editor.soft_wrap;
        let line_numbers = settings.editor.line_numbers;
        let editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .soft_wrap(soft_wrap)
                .line_number(line_numbers)
        });
        let overlay_input = cx.new(|cx| InputState::new(window, cx));
        let shortcut_filter = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Filter shortcuts by action or key…")
        });
        let task_input = cx.new(|cx| InputState::new(window, cx));
        let task_edit_input = cx.new(|cx| InputState::new(window, cx));

        let editor_sub = cx.subscribe_in(&editor, window, Self::on_editor_event);
        let weak_app = cx.weak_entity();
        let keystroke_sub = cx.intercept_keystrokes(move |event, window, cx| {
            let intercepted = weak_app
                .update(cx, |this, cx| {
                    if this.workspace == Workspace::Settings
                        && this.overlay == Overlay::None
                        && this.recorder.is_some()
                        && this.recorder_focus.is_focused(window)
                    {
                        this.handle_recorder_keystroke(&event.keystroke, cx);
                        true
                    } else {
                        false
                    }
                })
                .unwrap_or(false);
            if intercepted {
                cx.stop_propagation();
            }
        });
        let subs = vec![
            keystroke_sub,
            cx.subscribe_in(&search, window, Self::on_search_event),
            cx.subscribe_in(&title, window, Self::on_title_event),
            cx.subscribe_in(&overlay_input, window, Self::on_overlay_event),
            cx.subscribe_in(&shortcut_filter, window, |this, _, ev, _, cx| {
                if matches!(ev, InputEvent::Focus | InputEvent::Change) {
                    this.recorder = None;
                    cx.notify();
                }
            }),
            cx.subscribe_in(&task_input, window, Self::on_task_input),
            cx.subscribe_in(&task_edit_input, window, Self::on_task_edit_input),
            cx.observe_window_activation(window, Self::on_activation),
        ];
        let controller = desktop.controller.clone();
        let tray_commands = cx.spawn_in(window, async move |this, cx| {
            loop {
                let command = commands.recv().await;
                let Ok(Ok(action)) = cx.update(|_, cx| {
                    this.update(cx, |this, cx| this.handle_tray_command(command, cx))
                }) else {
                    break;
                };
                // ShowWindow can synchronously call GPUI's resize callbacks.
                // Leave the app context available while Windows changes visibility.
                match action {
                    TrayWindowAction::Hide => controller.hide(),
                    TrayWindowAction::Show => {
                        controller.show();
                        let _ = cx.update(|window, cx| {
                            window.activate_window();
                            this.update(cx, |this, cx| match command {
                                TrayCommand::NewNote => {
                                    this.close_overlay(window, cx);
                                    this.new_note(window, cx);
                                }
                                TrayCommand::OpenSettings => {
                                    this.open_settings(window, cx);
                                }
                                _ => cx.notify(),
                            })
                        });
                    }
                    TrayWindowAction::Quit => break,
                    TrayWindowAction::None => {}
                }
            }
        });

        let (show_sidebar, show_list) = if settings.general.restore_panel_state {
            (settings.general.show_sidebar, settings.general.show_list)
        } else {
            (true, true)
        };
        let check_updates = settings.general.check_updates_on_startup;

        let mut this = Self {
            synced_available: store.active_synced_root().is_some(),
            store,
            notes_arg,
            settings,
            settings_path,
            keymap,
            settings_tab: SettingsTab::General,
            shortcut_filter,
            recorder: None,
            recorder_focus: cx.focus_handle(),
            update_state: UpdateState::Idle,
            update_task: None,
            filter: Filter::All,
            folders: Vec::new(),
            tags: Vec::new(),
            hits: Vec::new(),
            current: None,
            loaded_revision: None,
            external_conflict: None,
            dirty: false,
            save_task: None,
            reload_task: None,
            reload_pending: false,
            vault_watcher: None,
            status: settings_warning.map(Into::into).unwrap_or_default(),
            desktop,
            _tray_commands: tray_commands,
            show_sidebar,
            show_list,
            zen: false,
            preview: None,
            workspace: Workspace::Notes,
            return_to_tasks: None,
            task_view: TaskView::AllOpen,
            confirm_clear_dropped: false,
            task_selection: None,
            tasks_focus: cx.focus_handle(),
            task_input,
            task_edit_input,
            task_edit: None,
            tasks_scroll: ScrollHandle::new(),
            search,
            title,
            editor,
            editor_sub,
            overlay: Overlay::None,
            overlay_input,
            overlay_items: Vec::new(),
            overlay_snips: Vec::new(),
            overlay_sel: 0,
            folder_choices: Vec::new(),
            overlay_note: None,
            overlay_folder: String::new(),
            _subs: subs,
        };
        this.start_vault_watcher(window, cx);
        this.refresh(cx);
        this.search.update(cx, |s, cx| s.focus(window, cx));
        if check_updates {
            this.check_for_updates(false, cx);
        }
        this
    }

    pub(crate) fn tooltip(&self, label: &str, action_id: &str) -> String {
        shortcuts::tooltip_with_shortcut(&self.settings, label, action_id)
    }

    pub(crate) fn save_settings(&mut self, cx: &mut Context<Self>) {
        self.apply_tray_settings();
        let Some(path) = self.settings_path.as_deref() else {
            return;
        };
        if let Err(err) = settings::save_to(path, &self.settings) {
            self.fail("Could not save settings", err, cx);
        } else {
            self.status = SharedString::default();
        }
    }

    pub(crate) fn apply_tray_settings(&self) {
        self.desktop.tray.set_settings(self.settings.tray);
        self.desktop
            .tray
            .set_icon_visible(effective_tray(self.settings.tray, self.desktop.no_tray));
    }

    pub(crate) fn persist_panel_state(&mut self, cx: &mut Context<Self>) {
        if self.settings.general.restore_panel_state {
            self.settings.general.show_sidebar = self.show_sidebar;
            self.settings.general.show_list = self.show_list;
            self.save_settings(cx);
        }
    }

    pub(crate) fn apply_theme(&self, window: &mut Window, cx: &mut App) {
        apply_theme_preference(self.settings.appearance.theme, window, cx);
    }

    pub(crate) fn apply_editor_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.editor.read(cx).value().to_string();
        let selection = self.editor.read(cx).selected_range();
        let soft_wrap = self.settings.editor.soft_wrap;
        let line_numbers = self.settings.editor.line_numbers;
        let editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .soft_wrap(soft_wrap)
                .line_number(line_numbers)
        });
        editor.update(cx, |s, cx| {
            s.set_value(text, window, cx);
            s.set_selected_range(selection, cx);
        });
        self.editor_sub = cx.subscribe_in(&editor, window, Self::on_editor_event);
        self.editor = editor;
    }

    pub(crate) fn apply_shortcuts(&mut self, cx: &mut Context<Self>) {
        self.keymap.apply(&self.settings, cx);
    }

    fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.workspace == Workspace::Settings {
            self.close_settings(window, cx);
            return;
        }
        if !self.flush_save(cx) {
            return;
        }
        self.cancel_task_edit(window, cx);
        self.overlay = Overlay::None;
        self.recorder = None;
        self.zen = false;
        self.workspace = Workspace::Settings;
        cx.notify();
    }

    pub(crate) fn close_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.recorder = None;
        self.workspace = Workspace::Notes;
        if self.current.is_some() && self.preview.is_none() {
            self.focus_editor(window, cx);
        } else {
            self.search.update(cx, |s, cx| s.focus(window, cx));
        }
        cx.notify();
    }

    pub(crate) fn choose_notes_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose notes folder".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else { return };
            let Some(dir) = paths.into_iter().next() else { return };
            this.update_in(cx, |this, window, cx| {
                this.switch_notes_folder(Some(dir), window, cx)
            })
            .ok();
        })
        .detach();
    }

    pub(crate) fn choose_synced_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose synced folder".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else { return };
            let Some(dir) = paths.into_iter().next() else { return };
            this.update_in(cx, |this, window, cx| {
                this.set_synced_folder(Some(dir), window, cx);
            }).ok();
        }).detach();
    }

    pub(crate) fn set_synced_folder(
        &mut self,
        folder: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(path) = &folder
            && let Err(err) = Store::validate_synced_folder(&self.store.root, path)
        {
            self.fail("Could not connect synced folder", err, cx);
            return;
        }
        if !self.flush_save(cx) {
            return;
        }
        self.settings.synced_folder = folder.clone();
        self.save_settings(cx);
        self.store.synced_folder = folder;
        self.store.sync_from_disk();
        self.synced_available = self.store.active_synced_root().is_some();
        self.reconcile_current_note(window, cx, true);
        self.reload_task = None;
        self.reload_pending = false;
        self.vault_watcher = None;
        self.start_vault_watcher(window, cx);
        self.refresh_after_sync(cx);
    }

    pub(crate) fn switch_notes_folder(
        &mut self,
        new_dir: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.flush_save(cx) {
            return;
        }
        let target = new_dir
            .clone()
            .unwrap_or_else(settings::default_notes_dir);
        if let Some(path) = &self.settings.synced_folder
            && let Err(err) = Store::validate_synced_folder(&target, path)
            && err.kind() == std::io::ErrorKind::InvalidInput
        {
            self.fail("Could not change notes folder", err, cx);
            return;
        }
        if self.notes_arg.is_some() {
            if let Err(err) = Store::open(target) {
                self.fail("Could not open folder", err, cx);
                return;
            }
            self.settings.general.notes_dir = new_dir;
            self.save_settings(cx);
            self.status = "Saved default folder (active session uses command-line folder)".into();
            cx.notify();
            return;
        }
        let current_key = single::instance_key(&self.store.root);
        let new_key = single::instance_key(&target);
        let new_guard = if new_key != current_key {
            match single::try_acquire(&target) {
                Some(guard) => Some(guard),
                None => {
                    let target_title = format!("Notes — {}", target.display());
                    let _ = single::acquire_or_activate(&target, &target_title, false);
                    self.status = "Another Notes window is already open for that folder".into();
                    cx.notify();
                    return;
                }
            }
        } else {
            None
        };
        let new_store = match Store::open_with_sync(target.clone(), self.settings.synced_folder.clone()) {
            Ok(store) => store,
            Err(err) => {
                self.fail("Could not open folder", err, cx);
                return;
            }
        };
        if let Some(guard) = new_guard {
            self.desktop.instance_guard = guard;
            let folder_name = tray_folder_name(&target, &new_key);
            self.desktop
                .tray
                .set_identity(new_key, folder_name.as_deref());
        }
        self.settings.general.notes_dir = new_dir;
        self.save_settings(cx);
        self.vault_watcher = None;
        self.store = new_store;
        self.synced_available = self.store.active_synced_root().is_some();
        self.reload_task = None;
        self.reload_pending = false;
        self.current = None;
        self.loaded_revision = None;
        self.external_conflict = None;
        self.save_task = None;
        self.preview = None;
        self.dirty = false;
        self.filter = Filter::All;
        self.return_to_tasks = None;
        self.task_selection = None;
        self.editor.update(cx, |s, cx| s.set_value("", window, cx));
        window.set_window_title(&format!("Notes — {}", self.store.root.display()));
        self.start_vault_watcher(window, cx);
        self.refresh_after_sync(cx);
    }

    fn check_for_updates(&mut self, user_initiated: bool, cx: &mut Context<Self>) {
        if matches!(
            self.update_state,
            UpdateState::Checking | UpdateState::Installing(_)
        ) {
            return;
        }
        if user_initiated {
            self.update_state = UpdateState::Checking;
            cx.notify();
        }
        self.update_task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { updater::check_for_update() })
                .await;
            this.update(cx, |this, cx| {
                this.update_state = match result {
                    Ok(CheckOutcome::Available(info)) => UpdateState::Available(info),
                    Ok(CheckOutcome::UpToDate) => {
                        if user_initiated {
                            UpdateState::UpToDate
                        } else {
                            UpdateState::Idle
                        }
                    }
                    Err(err) => {
                        if user_initiated {
                            UpdateState::Error(err)
                        } else {
                            UpdateState::Idle
                        }
                    }
                };
                cx.notify();
            })
            .ok();
        }));
    }

    fn install_update(&mut self, info: UpdateInfo, cx: &mut Context<Self>) {
        if matches!(self.update_state, UpdateState::Installing(_)) {
            return;
        }
        if !self.flush_save(cx) {
            return;
        }
        self.update_state = UpdateState::Installing(info.version.clone());
        cx.notify();
        let notes_arg = self.notes_arg.clone();
        self.update_task = Some(cx.spawn(async move |this, cx| {
            let download_info = info.clone();
            let prepared = cx
                .background_executor()
                .spawn(async move { updater::download_and_prepare(&download_info) })
                .await;
            this.update(cx, |this, cx| match prepared {
                Ok(prepared) => {
                    if !this.flush_save(cx) {
                        this.update_state = UpdateState::Available(info);
                        cx.notify();
                        return;
                    }
                    match updater::apply_and_relaunch(&prepared, notes_arg.as_deref()) {
                        Ok(()) => {
                            let _ = this.quit(cx);
                        }
                        Err(err) => {
                            this.update_state = UpdateState::Error(err);
                            cx.notify();
                        }
                    }
                }
                Err(err) => {
                    this.update_state = UpdateState::Error(err);
                    cx.notify();
                }
            })
            .ok();
        }));
    }

    fn should_close(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.flush_save(cx) {
            return false;
        }
        if !self.desktop.allow_quit
            && effective_tray(self.settings.tray, self.desktop.no_tray)
            && self.settings.tray.close_action == CloseAction::Tray
        {
            let controller = self.desktop.controller.clone();
            cx.foreground_executor()
                .spawn(async move { controller.hide() })
                .detach();
            false
        } else {
            self.desktop.tray.shutdown();
            true
        }
    }

    fn quit(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.flush_save(cx) {
            return false;
        }
        self.desktop.allow_quit = true;
        self.desktop.tray.shutdown();
        cx.quit();
        true
    }

    fn handle_tray_command(
        &mut self,
        command: TrayCommand,
        cx: &mut Context<Self>,
    ) -> TrayWindowAction {
        let controller = &self.desktop.controller;
        let tray_enabled = effective_tray(self.settings.tray, self.desktop.no_tray);
        match command {
            TrayCommand::Quit => {
                if self.quit(cx) {
                    TrayWindowAction::Quit
                } else {
                    TrayWindowAction::Show
                }
            }
            TrayCommand::ToggleStartup => {
                self.set_startup_enabled(!settings::is_startup_enabled(), cx);
                TrayWindowAction::None
            }
            TrayCommand::MinimizeToTray => {
                if controller.has_modal_popup() {
                    TrayWindowAction::None
                } else {
                    self.flush_save(cx);
                    TrayWindowAction::Hide
                }
            }
            TrayCommand::ToggleFromTray if tray_enabled && controller.is_visible() => {
                if controller.has_modal_popup() {
                    TrayWindowAction::None
                } else {
                    self.flush_save(cx);
                    TrayWindowAction::Hide
                }
            }
            TrayCommand::Activate
                if tray_enabled
                    && self.settings.tray.relaunch_action == RelaunchAction::Toggle
                    && controller.is_visible()
                    && controller.is_focused() =>
            {
                if controller.has_modal_popup() {
                    TrayWindowAction::None
                } else {
                    self.flush_save(cx);
                    TrayWindowAction::Hide
                }
            }
            _ => TrayWindowAction::Show,
        }
    }

    pub(crate) fn set_startup_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if let Err(err) = settings::set_startup_enabled(enabled) {
            self.fail("Could not update startup", err, cx);
        } else {
            self.status = SharedString::default();
            cx.notify();
        }
    }

    /// Recompute everything derived from the store: sidebar and note list.
    fn refresh(&mut self, cx: &mut Context<Self>) {
        // A scan started before a local store update may contain stale data.
        self.reload_pending |= self.reload_task.is_some();
        self.folders = self.store.folders();
        self.refresh_index(cx);
    }

    fn refresh_index(&mut self, cx: &mut Context<Self>) {
        self.tags = self.store.tags();
        if let Filter::Folder(f) = &self.filter
            && !self.folders.contains(f)
        {
            self.filter = Filter::All;
        }
        let query = self.search.read(cx).value().to_string();
        let (folder, tag) = match &self.filter {
            Filter::All => (None, None),
            Filter::Folder(f) => (Some(f.as_str()), None),
            Filter::Tag(t) => (None, Some(t.as_str())),
        };
        self.hits = self.store.search(&query, folder, tag);
        cx.notify();
    }

    fn set_filter(&mut self, filter: Filter, cx: &mut Context<Self>) {
        self.task_edit = None;
        self.workspace = Workspace::Notes;
        self.recorder = None;
        self.return_to_tasks = None;
        self.filter = filter;
        self.refresh(cx);
    }

    fn fail(&mut self, what: &str, err: std::io::Error, cx: &mut Context<Self>) {
        self.status = format!("{what}: {err}").into();
        cx.notify();
    }

    fn focus_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |s, cx| s.focus(window, cx));
    }

    // ---- current note ----

    fn open_note(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        if !self.flush_save(cx) {
            return;
        }
        self.cancel_task_edit(window, cx);
        self.workspace = Workspace::Notes;
        self.recorder = None;
        self.return_to_tasks = None;
        if self.current.as_ref() == Some(&path) {
            cx.notify();
            return;
        }
        let Some(i) = self.store.index_of(&path) else { return };
        self.current = Some(path);
        self.preview = None;
        self.load_current_note(i, window, cx);
        cx.notify();
    }

    fn load_current_note(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        let title = self.store.notes[i].title.clone();
        self.title.update(cx, |s, cx| s.set_value(title, window, cx));
        self.load_current_body(i, window, cx);
    }

    fn load_current_body(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        let note = &self.store.notes[i];
        let content = note.content.clone();
        self.loaded_revision = Some(note.revision.clone());
        self.external_conflict = None;
        self.save_task = None;
        self.dirty = false;
        self.editor.update(cx, |s, cx| s.set_value(content, window, cx));
    }

    /// Open a note found by `query` (empty: just open it) and jump to and
    /// select the first match inside the note.
    fn open_hit(
        &mut self,
        path: PathBuf,
        query: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_note(path.clone(), window, cx);
        if self.current.as_ref() != Some(&path) {
            return;
        }
        let found = self
            .store
            .index_of(&path)
            .and_then(|i| self.store.match_range(i, &query));
        if let Some(range) = found {
            self.preview = None;
            self.focus_editor(window, cx);
            // The editor can only scroll to text it has already laid out.
            Self::after_layout(window, cx, move |this, window, cx| {
                this.jump_to(range, window, cx)
            });
        }
    }

    /// Run `f` once the editor has drawn its current text.
    fn after_layout(
        window: &mut Window,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) {
        cx.on_next_frame(window, |_, window, cx| cx.on_next_frame(window, f));
        cx.notify();
    }

    /// Select `range` in the editor and scroll it into view.
    fn jump_to(&mut self, range: Range<usize>, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |s, cx| {
            // Moving the cursor is what scrolls.
            let position = s.text().offset_to_position(range.start);
            s.set_cursor_position(position, window, cx);
            s.set_selected_range(range, cx);
        });
    }

    fn close_note(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.flush_save(cx) {
            return;
        }
        self.current = None;
        self.loaded_revision = None;
        self.external_conflict = None;
        self.save_task = None;
        self.return_to_tasks = None;
        self.preview = None;
        self.dirty = false;
        self.editor.update(cx, |s, cx| s.set_value("", window, cx));
        cx.notify();
    }

    fn schedule_save(&mut self, cx: &mut Context<Self>) {
        self.dirty = true;
        if self.external_conflict.is_some() {
            return;
        }
        let delay = Duration::from_millis(self.settings.editor.autosave_delay_ms);
        self.save_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            this.update(cx, |this, cx| this.flush_save(cx)).ok();
        }));
    }

    /// Write the editor's text to disk if the user changed it.
    fn flush_save(&mut self, cx: &mut Context<Self>) -> bool {
        if self.external_conflict.is_some() {
            return false;
        }
        if !self.dirty {
            return true;
        }
        let Some(path) = self.current.clone() else {
            self.dirty = false;
            return true;
        };
        let text = self.editor.read(cx).value().to_string();
        if self.store.index_of(&path).is_some_and(|i| self.store.notes[i].content == text) {
            self.save_task = None;
            self.dirty = false;
            self.status = SharedString::default();
            cx.notify();
            return true;
        }
        let result = match &self.loaded_revision {
            Some(revision) => self.store.save_checked(&path, revision, &text),
            None => self.store.save(&path, &text),
        };
        match result {
            Ok(()) => {
                self.loaded_revision = self.store.index_of(&path)
                    .map(|i| self.store.notes[i].revision.clone());
            }
            Err(e) if is_revision_conflict(&e) => {
                self.mark_external_conflict(path);
                self.refresh_after_sync(cx);
                return false;
            }
            Err(e) => {
                self.fail("Could not save", e, cx);
                return false;
            }
        }
        self.save_task = None;
        self.dirty = false;
        self.status = SharedString::default();
        self.refresh_after_sync(cx);
        true
    }

    fn mark_external_conflict(&mut self, path: PathBuf) {
        self.external_conflict = Some(path);
        self.save_task = None;
    }

    fn commit_title(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.current.clone() else { return };
        let Some(i) = self.store.index_of(&path) else { return };
        let old = self.store.notes[i].title.clone();
        let new = self.title.read(cx).value().to_string();
        if new.trim() == old {
            return;
        }
        if !self.flush_save(cx) {
            return;
        }
        match self.store.rename(&path, &new) {
            Ok(new_path) => {
                if self.task_view == TaskView::List(path) {
                    self.task_view = TaskView::List(new_path.clone());
                    self.update_task_placeholder(window, cx);
                }
                self.current = Some(new_path);
                self.reconcile_current_note(window, cx, true);
                self.status = SharedString::default();
            }
            Err(e) => {
                self.title.update(cx, |s, cx| s.set_value(old, window, cx));
                self.fail("Could not rename", e, cx);
            }
        }
        self.refresh(cx);
    }

    fn new_note(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.flush_save(cx) {
            return;
        }
        let folder = match &self.filter {
            Filter::Folder(f) => f.clone(),
            _ => String::new(),
        };
        if matches!(self.filter, Filter::Tag(_)) {
            self.filter = Filter::All;
        }
        self.zen = false;
        self.search.update(cx, |s, cx| s.set_value("", window, cx));
        match self.store.create(&folder, "Untitled") {
            Ok(path) => {
                self.refresh(cx);
                self.open_note(path, window, cx);
                self.title.update(cx, |s, cx| {
                    s.focus(window, cx);
                    s.select_all(window, cx);
                });
            }
            Err(e) => self.fail("Could not create note", e, cx),
        }
    }

    fn delete_note(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let is_current = self.current.as_ref() == Some(&path);
        match self.store.delete(&path) {
            Ok(()) => {
                if is_current {
                    self.dirty = false;
                    self.close_note(window, cx);
                }
                self.status = "Moved to the .trash folder".into();
            }
            Err(e) => self.fail("Could not delete", e, cx),
        }
        self.refresh(cx);
    }

    /// The folder new and imported notes go to: the selected one, else the root.
    fn current_folder(&self) -> String {
        match &self.filter {
            Filter::Folder(f) => f.clone(),
            _ => String::new(),
        }
    }

    // ---- organising notes and folders ----

    /// Move a note. The open note stays open under its new path.
    fn move_note_to(
        &mut self,
        path: PathBuf,
        folder: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Pending edits must reach the file before it moves.
        if !self.flush_save(cx) {
            return;
        }
        match self.store.move_note(&path, &folder) {
            Ok(new_path) if new_path != path => {
                if self.current.as_ref() == Some(&path) {
                    // A name clash can change the title.
                    if let Some(i) = self.store.index_of(&new_path) {
                        let title = self.store.notes[i].title.clone();
                        self.title.update(cx, |s, cx| s.set_value(title, window, cx));
                    }
                    self.current = Some(new_path);
                    self.reconcile_current_note(window, cx, true);
                }
                self.status = format!("Moved to {}", folder_label(&folder)).into();
            }
            Ok(_) => {}
            Err(e) => self.fail("Could not move", e, cx),
        }
        self.refresh(cx);
    }

    fn copy_note_to(&mut self, path: PathBuf, folder: String, cx: &mut Context<Self>) {
        if !self.flush_save(cx) {
            return;
        }
        match self.store.copy_note(&path, &folder) {
            Ok(copy) => {
                let name = copy.file_stem().unwrap_or_default().to_string_lossy().into_owned();
                self.status = format!("Copied as \"{name}\" in {}", folder_label(&folder)).into();
            }
            Err(e) => self.fail("Could not copy", e, cx),
        }
        self.refresh(cx);
    }

    /// Copy a note within its own folder.
    fn duplicate_note(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let Some(i) = self.store.index_of(&path) else { return };
        let folder = self.store.notes[i].folder.clone();
        self.copy_note_to(path, folder, cx);
    }

    /// Ask where to move or copy a note, using the overlay as a folder picker.
    fn pick_folder(
        &mut self,
        overlay: Overlay,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.overlay_note = Some(path);
        self.folder_choices = std::iter::once(String::new())
            .chain(self.folders.iter().cloned())
            .collect();
        self.show_overlay(overlay, window, cx);
    }

    fn rename_folder_prompt(&mut self, folder: String, window: &mut Window, cx: &mut Context<Self>) {
        let name = folder.rsplit('/').next().unwrap_or(&folder).to_string();
        self.overlay_folder = folder;
        self.show_overlay(Overlay::RenameFolder, window, cx);
        self.overlay_input.update(cx, |s, cx| {
            s.set_value(name, window, cx);
            s.select_all(window, cx);
        });
    }

    /// A folder was renamed or moved: keep the open note and the filter on it.
    fn folder_moved(&mut self, old: &str, new: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Filter::Folder(f) = &self.filter
            && let Some(moved) = rebase_folder(f, old, new)
        {
            self.filter = Filter::Folder(moved);
        }
        let root = &self.store.root;
        let relative = self.current.as_ref().and_then(|p| p.strip_prefix(root.join(old)).ok());
        if let Some(relative) = relative {
            self.current = Some(root.join(new).join(relative));
        }
        self.reconcile_current_note(window, cx, true);
    }

    fn rename_folder_to(
        &mut self,
        folder: String,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.flush_save(cx) {
            return;
        }
        match self.store.rename_folder(&folder, &name) {
            Ok(new) => self.folder_moved(&folder, &new, window, cx),
            Err(e) => self.fail("Could not rename folder", e, cx),
        }
        self.refresh(cx);
    }

    fn move_folder_to(
        &mut self,
        folder: String,
        into: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.flush_save(cx) {
            return;
        }
        match self.store.move_folder(&folder, &into) {
            Ok(new) if new != folder => {
                self.folder_moved(&folder, &new, window, cx);
                self.status = format!("Moved folder to {}", folder_label(&into)).into();
            }
            Ok(_) => {}
            Err(e) => self.fail("Could not move folder", e, cx),
        }
        self.refresh(cx);
    }

    fn delete_folder_now(&mut self, folder: String, window: &mut Window, cx: &mut Context<Self>) {
        if !self.flush_save(cx) {
            return;
        }
        let inside = self.store.root.join(&folder);
        let holds_current = self.current.as_ref().is_some_and(|p| p.starts_with(&inside));
        match self.store.delete_folder(&folder) {
            Ok(()) => {
                if holds_current {
                    self.close_note(window, cx);
                }
                self.status = "Folder moved to the .trash folder".into();
            }
            Err(e) => self.fail("Could not delete folder", e, cx),
        }
        self.refresh(cx);
    }

    fn new_note_in(&mut self, folder: String, window: &mut Window, cx: &mut Context<Self>) {
        self.filter = Filter::Folder(folder);
        self.new_note(window, cx);
    }

    fn new_subfolder(&mut self, folder: String, window: &mut Window, cx: &mut Context<Self>) {
        self.set_filter(Filter::Folder(folder), cx);
        self.show_overlay(Overlay::NewFolder, window, cx);
    }

    // ---- import ----

    /// Let the user pick .md / .txt files and copy them into `folder`.
    fn import_dialog(&mut self, folder: String, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Import".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(files))) = picked.await else { return };
            this.update_in(cx, |this, window, cx| this.import_paths(files, folder, window, cx))
                .ok();
        })
        .detach();
    }

    fn import_paths(
        &mut self,
        files: Vec<PathBuf>,
        folder: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.store.import(&files, &folder) {
            Ok((notes, skipped)) => {
                let mut status = format!("Imported {} note{}", notes.len(), plural(notes.len()));
                if skipped > 0 {
                    status.push_str(&format!(
                        ", skipped {skipped} unsupported file{}",
                        plural(skipped)
                    ));
                }
                self.status = status.into();
                self.refresh(cx);
                if let Some(first) = notes.into_iter().next() {
                    self.open_note(first, window, cx);
                }
            }
            Err(e) => self.fail("Could not import", e, cx),
        }
    }

    fn toggle_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.workspace != Workspace::Notes || !self.current.as_deref().is_some_and(is_markdown) {
            return;
        }
        if !self.flush_save(cx) {
            return;
        }
        if self.preview.take().is_some() {
            self.focus_editor(window, cx);
        } else if let Some(i) = self.current.as_deref().and_then(|path| self.store.index_of(path)) {
            let source = self.store.notes[i].content.clone();
            let state = cx.new(|cx| TextViewState::markdown(&source, cx));
            self.preview = Some(Preview { state, source });
        }
        cx.notify();
    }

    // ---- editor line commands ----

    /// Run a line command on the editor's text and selection.
    fn edit_lines(
        &mut self,
        command: impl FnOnce(&str, Range<usize>) -> Option<Edit>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.current.is_none() {
            return;
        }
        let state = self.editor.read(cx);
        let Some(edit) = command(&state.value(), state.selected_range()) else { return };
        self.editor.update(cx, |s, cx| {
            s.set_selected_range(edit.range, cx);
            s.replace(edit.text, window, cx);
            s.set_selected_range(edit.select, cx);
        });
        self.schedule_save(cx);
    }

    fn select_in_editor(
        &mut self,
        pick: impl FnOnce(&str, Range<usize>) -> Option<Range<usize>>,
        add: bool,
        cx: &mut Context<Self>,
    ) {
        let state = self.editor.read(cx);
        let had_selection = !state.selected_range().is_empty();
        let Some(range) = pick(&state.value(), state.selected_range()) else { return };
        self.editor.update(cx, |s, cx| {
            if add && had_selection {
                s.add_selection(range, cx);
            } else {
                s.set_selected_range(range, cx);
            }
        });
    }

    // ---- overlay (find / new folder / go to line / folder picker / rename) ----

    fn show_overlay(&mut self, overlay: Overlay, window: &mut Window, cx: &mut Context<Self>) {
        if overlay == Overlay::GoToLine && self.current.is_none() {
            return;
        }
        self.recorder = None;
        self.overlay = overlay;
        let placeholder = match overlay {
            Overlay::NewFolder => "New folder name  (use / for subfolders)",
            Overlay::GoToLine => "Go to line number",
            Overlay::MoveTo => "Move to folder…",
            Overlay::CopyTo => "Copy to folder…",
            Overlay::RenameFolder => "New folder name",
            _ => "Find a note by title or text…",
        };
        self.overlay_input.update(cx, |s, cx| {
            s.set_value("", window, cx);
            s.set_placeholder(placeholder, window, cx);
            s.focus(window, cx);
        });
        self.update_overlay_items(cx);
    }

    fn update_overlay_items(&mut self, cx: &mut Context<Self>) {
        let query = self.overlay_input.read(cx).value().to_string();
        self.overlay_items.clear();
        self.overlay_snips.clear();
        match self.overlay {
            Overlay::Switcher => {
                // Notes containing the words first (title matches lead), each
                // with its matching line; then looser fuzzy title matches.
                if !query.trim().is_empty() {
                    for hit in self.store.search(&query, None, None) {
                        self.overlay_items.push(hit.index);
                        self.overlay_snips.push(hit.snippet);
                    }
                }
                let listed: HashSet<usize> = self.overlay_items.iter().copied().collect();
                for index in self.store.fuzzy_titles_all(&query) {
                    if !listed.contains(&index) {
                        self.overlay_items.push(index);
                        self.overlay_snips.push(String::new());
                    }
                }
            }
            Overlay::MoveTo | Overlay::CopyTo => {
                let query = query.trim().to_lowercase();
                self.overlay_items = (0..self.folder_choices.len())
                    .filter(|&i| folder_label(&self.folder_choices[i]).to_lowercase().contains(&query))
                    .collect();
            }
            _ => {}
        }
        self.overlay_sel = 0;
        cx.notify();
    }

    fn close_overlay(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlay == Overlay::None {
            return;
        }
        self.overlay = Overlay::None;
        if self.workspace == Workspace::Tasks {
            self.focus_tasks(window, cx);
        } else if self.workspace == Workspace::Notes && self.current.is_some() {
            self.focus_editor(window, cx);
        } else if self.workspace == Workspace::Notes {
            self.search.update(cx, |s, cx| s.focus(window, cx));
        }
        cx.notify();
    }

    fn confirm_overlay(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typed = self.overlay_input.read(cx).value().to_string();
        match self.overlay {
            Overlay::Switcher => {
                if let Some(&i) = self.overlay_items.get(self.overlay_sel) {
                    let path = self.store.notes[i].path.clone();
                    // A row with a snippet matched in the text: jump to the match.
                    if self.overlay_snips.get(self.overlay_sel).is_some_and(|s| !s.is_empty()) {
                        self.open_hit(path, typed, window, cx);
                    } else {
                        self.open_note(path, window, cx);
                    }
                }
            }
            Overlay::MoveTo | Overlay::CopyTo => {
                let choice = self.overlay_items.get(self.overlay_sel).map(|&i| self.folder_choices[i].clone());
                if let (Some(folder), Some(path)) = (choice, self.overlay_note.take()) {
                    if self.overlay == Overlay::MoveTo {
                        self.move_note_to(path, folder, window, cx);
                    } else {
                        self.copy_note_to(path, folder, cx);
                    }
                }
            }
            Overlay::RenameFolder => {
                let folder = std::mem::take(&mut self.overlay_folder);
                self.rename_folder_to(folder, typed, window, cx);
            }
            Overlay::NewFolder => {
                let folder = match &self.filter {
                    Filter::Folder(parent) => format!("{parent}/{typed}"),
                    _ => typed,
                };
                match self.store.create_folder(&folder) {
                    Ok(()) => {
                        self.refresh(cx);
                        let made = folder.trim_matches('/').replace('\\', "/");
                        if self.folders.contains(&made) {
                            self.filter = Filter::Folder(made);
                            self.refresh(cx);
                        }
                    }
                    Err(e) => self.fail("Could not create folder", e, cx),
                }
            }
            Overlay::GoToLine => {
                if let Ok(line) = typed.trim().parse::<u32>() {
                    let position = Position::new(line.saturating_sub(1), 0);
                    let offset = self.editor.read(cx).text().position_to_offset(&position);
                    self.jump_to(offset..offset, window, cx);
                }
            }
            Overlay::None => {}
        }
        self.close_overlay(window, cx);
    }

    fn move_overlay_sel(&mut self, delta: isize, cx: &mut Context<Self>) {
        let count = self.overlay_items.len().min(OVERLAY_ROWS);
        if count > 0 {
            self.overlay_sel =
                (self.overlay_sel as isize + delta).rem_euclid(count as isize) as usize;
            cx.notify();
        }
    }

    // ---- events ----

    fn on_search_event(
        &mut self,
        _: &Entity<InputState>,
        ev: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match ev {
            InputEvent::Change => self.refresh_index(cx),
            InputEvent::PressEnter { .. } => {
                if let Some(hit) = self.hits.first() {
                    let path = self.store.notes[hit.index].path.clone();
                    let query = self.search.read(cx).value().to_string();
                    self.open_hit(path, query, window, cx);
                    self.focus_editor(window, cx);
                }
            }
            _ => {}
        }
    }

    fn on_title_event(
        &mut self,
        _: &Entity<InputState>,
        ev: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match ev {
            InputEvent::PressEnter { .. } => {
                self.commit_title(window, cx);
                self.focus_editor(window, cx);
            }
            InputEvent::Blur => self.commit_title(window, cx),
            _ => {}
        }
    }

    fn on_editor_event(
        &mut self,
        _: &Entity<EditorState>,
        ev: &InputEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(ev, InputEvent::Change) && self.current.is_some() {
            self.schedule_save(cx);
        }
    }

    fn on_overlay_event(
        &mut self,
        _: &Entity<InputState>,
        ev: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match ev {
            InputEvent::Change => self.update_overlay_items(cx),
            InputEvent::PressEnter { .. } => self.confirm_overlay(window, cx),
            _ => {}
        }
    }

    fn start_vault_watcher(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (watcher, changes) = match VaultWatcher::new(&self.store.root, self.store.active_synced_root()) {
            Ok(watch) => watch,
            Err(err) => {
                self.status = format!("Could not watch the notes folder: {err}").into();
                return;
            }
        };
        let task = cx.spawn_in(window, async move |this, cx| {
            let background = cx.background_executor().clone();
            let debounce = Duration::from_millis(200);
            loop {
                changes.recv().await;
                loop {
                    background.timer(debounce).await;
                    if !changes.take_pending() {
                        break;
                    }
                }
                let Ok(Ok(())) = cx.update(|window, cx| {
                    this.update(cx, |this, cx| this.sync_external_changes(window, cx))
                }) else {
                    break;
                };
            }
        });
        self.vault_watcher = Some((task, watcher));
        // Catch edits between opening the store and registering the watch.
        self.sync_external_changes(window, cx);
    }

    /// Save when the window loses focus; pick up outside edits when it regains it.
    fn on_activation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if window.is_window_active() {
            if self.synced_available
                && !self.vault_watcher.as_ref().is_some_and(|(_, w)| w.watching_synced())
            {
                self.vault_watcher = None;
                self.start_vault_watcher(window, cx);
            } else {
                self.sync_external_changes(window, cx);
            }
        } else {
            self.flush_save(cx);
        }
    }

    fn sync_external_changes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.reload_task.is_some() {
            self.reload_pending = true;
            return;
        }
        let root = self.store.root.clone();
        let synced_folder = self.store.synced_folder.clone();
        let mut disk = Store { root, synced_folder, notes: Vec::new() };
        self.reload_task = Some(cx.spawn_in(window, async move |this, cx| {
            let (disk, folders, synced_available) = cx.background_executor().spawn(async move {
                disk.sync_from_disk();
                let folders = disk.folders();
                let synced_available = disk.active_synced_root().is_some();
                (disk, folders, synced_available)
            }).await;
            this.update_in(cx, |this, window, cx| {
                this.reload_task = None;
                if std::mem::take(&mut this.reload_pending) {
                    this.sync_external_changes(window, cx);
                } else if this.store.root == disk.root && this.store.synced_folder == disk.synced_folder {
                    let availability_changed = this.synced_available != synced_available;
                    this.synced_available = synced_available;
                    let changed = this.store.apply_disk_snapshot(disk.notes);
                    let current_changed = this.reconcile_current_note(window, cx, false);
                    if availability_changed || changed || current_changed || this.folders != folders {
                        this.folders = folders;
                        this.refresh_index(cx);
                        this.refresh_overlay(cx);
                    }
                    if availability_changed {
                        this.vault_watcher = None;
                        this.start_vault_watcher(window, cx);
                    }
                }
            }).ok();
        }));
    }

    fn reconcile_current_note(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        update_title: bool,
    ) -> bool {
        let Some(path) = self.current.clone() else { return false };
        if self.store.index_of(&path).is_some_and(|i| {
            self.loaded_revision.as_ref() == Some(&self.store.notes[i].revision)
        }) {
            return false;
        }
        if self.dirty {
            self.mark_external_conflict(path);
        } else {
            self.load_or_close_current_note(&path, window, cx, update_title);
        }
        true
    }

    fn refresh_after_sync(&mut self, cx: &mut Context<Self>) {
        self.refresh(cx);
        self.refresh_overlay(cx);
    }

    fn refresh_overlay(&mut self, cx: &mut Context<Self>) {
        if matches!(self.overlay, Overlay::MoveTo | Overlay::CopyTo) {
            self.folder_choices = std::iter::once(String::new())
                .chain(self.folders.iter().cloned())
                .collect();
        }
        if self.overlay != Overlay::None {
            self.update_overlay_items(cx);
        }
    }

    fn load_or_close_current_note(
        &mut self,
        path: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
        update_title: bool,
    ) {
        if let Some(i) = self.store.index_of(path) {
            if update_title {
                self.load_current_note(i, window, cx);
            } else {
                // The path (and thus the title) is unchanged. Keep any pending title edit.
                self.load_current_body(i, window, cx);
            }
        } else {
            self.close_note(window, cx);
            self.status = "Note was removed or moved on disk".into();
        }
    }

    fn reload_conflicted_note(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.external_conflict.clone() else { return };
        self.store.sync_from_disk();
        self.dirty = false;
        self.external_conflict = None;
        self.status = SharedString::default();
        self.load_or_close_current_note(&path, window, cx, true);
        self.refresh_after_sync(cx);
    }

    fn conflict_note_parts<'a>(&self, path: &'a Path) -> (&'a str, &'a str, String) {
        let title = path.file_stem().and_then(|name| name.to_str()).unwrap_or("Note");
        let ext = path.extension().and_then(|ext| ext.to_str()).unwrap_or("md");
        let folder = self.store.relative_path(path)
            .and_then(|relative| relative.rsplit_once('/').map(|(folder, _)| folder.to_string()))
            .unwrap_or_default();
        (title, ext, folder)
    }

    fn overwrite_conflicted_note(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.external_conflict.clone() else { return };
        self.store.sync_from_disk();
        let (title, ext, folder) = self.conflict_note_parts(&path);
        let text = self.editor.read(cx).value().to_string();
        let result = self.store.resolve_new_note_rel(&folder, title, ext).and_then(|destination| {
            if destination != path {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "Invalid note path"));
            }
            if let Some(index) = self.store.index_of(&destination) {
                let revision = self.store.notes[index].revision.clone();
                self.store.save_checked(&destination, &revision, &text)
            } else {
                self.store.save(&destination, &text)
            }
        });
        match result {
            Ok(()) => self.reload_conflicted_note(window, cx),
            Err(err) => {
                self.fail("Could not overwrite note", err, cx);
                self.refresh_after_sync(cx);
            }
        }
    }

    fn save_conflict_copy(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.external_conflict.clone() else { return };
        let (title, ext, folder) = self.conflict_note_parts(&path);
        let title = format!("{title} (conflict)");
        let text = self.editor.read(cx).value().to_string();
        let from_synced = self
            .store
            .synced_folder
            .as_deref()
            .is_some_and(|root| path.starts_with(root));
        let save_locally = from_synced && self.store.active_synced_root().is_none();
        let folder = if save_locally { "" } else { &folder };
        match self.store.create_with_content(folder, &title, ext, &text) {
            Ok(copy) => {
                self.reload_conflicted_note(window, cx);
                let name = copy.file_name().unwrap_or_default().to_string_lossy();
                self.status = if save_locally {
                    format!("Saved local copy as {name}")
                } else {
                    format!("Saved a copy as {name}")
                }.into();
                cx.notify();
            }
            Err(err) => self.fail("Could not save copy", err, cx),
        }
    }

    // ---- tasks workspace ----

    fn task_count(&self, view: &TaskView) -> usize {
        self.store
            .notes
            .iter()
            .flat_map(|note| &note.tasks)
            .filter(|task| view.includes(task))
            .count()
    }

    fn open_task_count(note: &Note) -> usize {
        note.tasks.iter().filter(|task| task.is_open()).count()
    }

    fn task_list_age(note: &Note) -> Option<String> {
        let elapsed = note.modified.elapsed().ok()?;
        let days = elapsed.as_secs() / 86_400;
        if elapsed <= Duration::from_secs(14 * 86_400) {
            return None;
        }
        Some(if days >= 30 {
            format!("{}mo", days / 30)
        } else {
            format!("{}w", days / 7)
        })
    }

    fn task_rows(&self) -> Vec<(&Note, &NoteTask)> {
        let mut notes: Vec<_> = self
            .store
            .notes
            .iter()
            .filter(|note| match &self.task_view {
                TaskView::List(path) => note.path == *path,
                _ => !note.tasks.is_empty(),
            })
            .collect();
        notes.sort_by(|a, b| (&a.title, &a.folder, &a.path).cmp(&(&b.title, &b.folder, &b.path)));
        notes
            .into_iter()
            .flat_map(|note| {
                note.tasks
                    .iter()
                    .filter(move |task| self.task_view.includes(task))
                    .map(move |task| (note, task))
            })
            .collect()
    }

    fn show_tasks(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.flush_save(cx) {
            return;
        }
        if let Some(back) = self.return_to_tasks.take() {
            // The title's blur handler can run after this button's click handler.
            self.commit_title(window, cx);
            if let TaskEditorReturn::Task(selection) = back {
                self.task_selection = self
                    .current
                    .as_deref()
                    .and_then(|path| self.store.index_of(path))
                    .map(|i| &self.store.notes[i])
                    .and_then(|note| selection.find(note).map(|marker| (&note.path, marker)))
                    .and_then(|(path, marker)| {
                        self.task_rows()
                            .iter()
                            .position(|(note, task)| {
                                &note.path == path && task.marker.start == marker
                            })
                    });
            }
        } else if self.workspace != Workspace::Tasks {
            self.open_task_view(TaskView::AllOpen, window, cx);
            return;
        }
        self.recorder = None;
        self.workspace = Workspace::Tasks;
        self.zen = false;
        self.focus_tasks(window, cx);
        self.reveal_task_selection();
        cx.notify();
    }

    fn open_task_view(&mut self, view: TaskView, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_task_edit(window, cx);
        if self.workspace != Workspace::Tasks || self.task_view != view {
            self.task_selection = None;
            self.tasks_scroll = ScrollHandle::new();
            self.task_input
                .update(cx, |s, cx| s.set_value("", window, cx));
        }
        self.recorder = None;
        self.workspace = Workspace::Tasks;
        self.zen = false;
        self.return_to_tasks = None;
        self.task_view = view;
        if !matches!(self.task_view, TaskView::Dropped) {
            self.confirm_clear_dropped = false;
        }
        self.update_task_placeholder(window, cx);
        self.focus_tasks(window, cx);
        cx.notify();
    }

    fn update_task_placeholder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let placeholder = match &self.task_view {
            TaskView::List(path) => self
                .store
                .index_of(path)
                .map(|i| format!("Add a task to {}…", self.store.notes[i].title)),
            TaskView::AllOpen => Some("Add a task to Inbox…".to_owned()),
            TaskView::Completed | TaskView::Dropped => None,
        };
        if let Some(placeholder) = placeholder {
            self.task_input
                .update(cx, |s, cx| s.set_placeholder(placeholder, window, cx));
        }
    }

    fn focus_tasks(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let count = self.task_rows().len();
        self.task_selection = self
            .task_selection
            .and_then(|i| count.checked_sub(1).map(|last| i.min(last)));
        self.tasks_focus.focus(window, cx);
    }

    fn reveal_task_selection(&self) {
        let Some(index) = self.task_selection else {
            return;
        };
        let rows = self.task_rows();
        let Some(prefix) = rows.get(..=index) else {
            return;
        };
        let groups = if matches!(self.task_view, TaskView::List(_)) {
            0
        } else {
            1 + prefix
                .windows(2)
                .filter(|pair| pair[0].0.path != pair[1].0.path)
                .count()
        };
        self.tasks_scroll.scroll_to_item(index + groups);
    }

    fn task_swap_partner(
        &self,
        rows: &[(&Note, &NoteTask)],
        index: usize,
        move_down: bool,
    ) -> Option<usize> {
        if !self.task_view.can_reorder() {
            return None;
        }
        let (note, task) = *rows.get(index)?;
        let list_id = task.list_id?;
        let mut offset = if move_down {
            index.checked_add(1)
        } else {
            index.checked_sub(1)
        };
        while let Some(j) = offset {
            let (other_note, other_task) = *rows.get(j)?;
            if other_note.path != note.path {
                break;
            }
            if other_task.list_id == Some(list_id) {
                return Some(j);
            }
            offset = if move_down {
                j.checked_add(1)
            } else {
                j.checked_sub(1)
            };
        }
        None
    }

    fn on_task_input(
        &mut self,
        input: &Entity<InputState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.workspace != Workspace::Tasks || !matches!(event, InputEvent::PressEnter { .. }) {
            return;
        }
        let text = input.read(cx).value().trim().to_owned();
        if text.is_empty() {
            return;
        }
        let path = match &self.task_view {
            TaskView::List(path) => path.clone(),
            TaskView::AllOpen => {
                let inbox = match self.store.resolve_new_note_rel("Tasks", "Inbox", "md") {
                    Ok(path) => path,
                    Err(err) => {
                        self.fail("Could not open Tasks/Inbox.md", err, cx);
                        return;
                    }
                };
                if self.store.index_of(&inbox).is_some() {
                    inbox
                } else if inbox.exists() {
                    self.store.reload();
                    inbox
                } else {
                    match self.store.create("Tasks", "Inbox") {
                        Ok(path) => path,
                        Err(err) => {
                            self.fail("Could not create Tasks/Inbox.md", err, cx);
                            return;
                        }
                    }
                }
            }
            TaskView::Completed | TaskView::Dropped => return,
        };
        match self.store.append_tasks(&path, &[text]) {
            Ok(_) => {
                input.update(cx, |s, cx| s.set_value("", window, cx));
                self.status = SharedString::default();
            }
            Err(err) => self.fail("Could not add task", err, cx),
        }
        self.update_task_note(&path, window, cx);
    }

    fn begin_task_edit(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let rows = self.task_rows();
        let Some(&(note, task)) = rows.get(index) else { return };
        let target = TaskTarget::new(note, task.marker.clone());
        let label = self
            .store
            .task_edit_label(&target.path, target.marker.clone())
            .unwrap_or_else(|| task.label.clone());
        self.task_selection = Some(index);
        self.task_edit = Some((target, label.clone()));
        self.task_edit_input.update(cx, |input, cx| {
            input.set_value(label, window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    fn cancel_task_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.task_edit.take().is_some() {
            self.task_edit_input
                .update(cx, |input, cx| input.set_value("", window, cx));
            self.focus_tasks(window, cx);
            cx.notify();
        }
    }

    fn finish_task_edit(
        &mut self,
        save: bool,
        refocus_tasks: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((target, original)) = self.task_edit.take() else { return };
        let label = self.task_edit_input.read(cx).value().to_owned();
        let trimmed = label.trim();
        if save && !trimmed.is_empty() && trimmed != original.trim() {
            let result = self.store.edit_task_label(
                &target.path,
                &target.revision,
                target.marker.clone(),
                &label,
            );
            match result {
                Ok(()) => {
                    self.status = SharedString::default();
                    self.update_task_note(&target.path, window, cx);
                }
                Err(err) => {
                    self.task_edit = Some((target, original));
                    self.fail("Could not edit task", err, cx);
                    return;
                }
            }
        }
        self.task_edit_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        if refocus_tasks {
            self.focus_tasks(window, cx);
        }
        cx.notify();
    }

    fn on_task_edit_input(
        &mut self,
        _: &Entity<InputState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(event, InputEvent::Blur) {
            self.finish_task_edit(true, false, window, cx);
        } else if matches!(event, InputEvent::PressEnter { .. }) {
            self.finish_task_edit(true, true, window, cx);
        }
    }

    fn edit_task_list(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.open_note(path.clone(), window, cx);
        if self.workspace == Workspace::Tasks || self.current.as_ref() != Some(&path) {
            return;
        }
        self.preview = None;
        self.return_to_tasks = Some(TaskEditorReturn::List);
        self.focus_editor(window, cx);
    }

    fn on_task_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.task_edit.is_some() {
            if event.keystroke.key.eq_ignore_ascii_case("escape") {
                cx.stop_propagation();
                self.cancel_task_edit(window, cx);
            }
            return;
        }
        if !self.tasks_focus.is_focused(window)
            || self.overlay != Overlay::None
        {
            return;
        }
        let modifiers = event.keystroke.modifiers;
        if modifiers.control || modifiers.shift || modifiers.platform {
            return;
        }
        let key = event.keystroke.key.as_str();
        let rows = self.task_rows();
        if matches!(key, "up" | "down") && !modifiers.alt {
            let Some(last) = rows.len().checked_sub(1) else {
                return;
            };
            self.task_selection = Some(if key == "up" {
                self.task_selection
                    .map_or(last, |i| i.saturating_sub(1).min(last))
            } else {
                self.task_selection.map_or(0, |i| (i + 1).min(last))
            });
            self.reveal_task_selection();
            cx.notify();
        } else {
            let Some(i) = self.task_selection else { return };
            let Some(&(note, task)) = rows.get(i) else {
                return;
            };
            let target = TaskTarget::new(note, task.marker.clone());
            if modifiers.alt {
                if !matches!(key, "up" | "down") {
                    return;
                }
                if let Some(partner) = self.task_swap_partner(&rows, i, key == "down") {
                    let marker = rows[partner].1.marker.clone();
                    self.move_task_row(i, target, marker, window, cx);
                }
            } else if key == "enter" {
                self.open_task(i, target, window, cx);
            } else if matches!(key, "e" | "f2") {
                self.begin_task_edit(i, window, cx);
            } else {
                let change = match key {
                    "space" => TaskChange::Status(if task.is_open() {
                        TaskStatus::Done
                    } else {
                        TaskStatus::Open
                    }),
                    "x" if self.task_view.can_reorder() => TaskChange::Status(TaskStatus::Dropped),
                    _ => return,
                };
                self.change_task_row(i, target, change, window, cx);
            }
        }
        cx.stop_propagation();
    }

    fn move_task_row(
        &mut self,
        row: usize,
        target: TaskTarget,
        partner_marker: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let result = self.store.swap_tasks(
            &target.path,
            &target.revision,
            target.marker,
            partner_marker,
        );
        self.update_task_note(&target.path, window, cx);
        match result {
            Ok(new_marker_start) => {
                self.status = SharedString::default();
                self.task_selection = self
                    .task_rows()
                    .iter()
                    .position(|(note, task)| {
                        note.path == target.path && task.marker.start == new_marker_start
                    })
                    .or(Some(row));
            }
            Err(err) => {
                self.task_selection = Some(row);
                self.fail("Could not reorder task", err, cx);
            }
        }
        self.focus_tasks(window, cx);
        self.reveal_task_selection();
        cx.notify();
    }

    fn open_task(
        &mut self,
        row: usize,
        target: TaskTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (i, j) = match self
            .store
            .resolve_task(&target.path, &target.revision, target.marker)
        {
            Ok(index) => index,
            Err(err) => {
                self.update_task_note(&target.path, window, cx);
                self.task_selection = Some(row);
                self.focus_tasks(window, cx);
                self.reveal_task_selection();
                self.fail("Could not open task", err, cx);
                return;
            }
        };
        let note = &self.store.notes[i];
        let range = note.tasks[j].line.clone();
        let selection = TaskSelection {
            source: note.content.clone(),
            line: range.clone(),
            unique_line: !note.tasks.iter().any(|task| {
                task.line != range && note.content[task.line.clone()] == note.content[range.clone()]
            }),
        };
        self.open_note(target.path.clone(), window, cx);
        if self.workspace == Workspace::Tasks || self.current.as_ref() != Some(&target.path) {
            return;
        }
        self.preview = None;
        self.return_to_tasks = Some(TaskEditorReturn::Task(selection));
        self.task_selection = Some(row);
        self.status = SharedString::default();
        self.focus_editor(window, cx);
        Self::after_layout(window, cx, move |this, window, cx| {
            if this.current.as_ref() == Some(&target.path)
                && this.return_to_tasks.is_some()
                && this.preview.is_none()
                && !this.dirty
                && this
                    .store
                    .index_of(&target.path)
                    .is_some_and(|i| this.store.notes[i].revision == target.revision)
            {
                this.jump_to(range, window, cx);
            }
        });
    }

    fn change_task_row(
        &mut self,
        row: usize,
        target: TaskTarget,
        change: TaskChange,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let TaskTarget {
            path,
            revision,
            marker,
        } = target;
        let result = match change {
            TaskChange::Status(status) => {
                self.store.set_task_status(&path, &revision, marker, status)
            }
        };
        self.update_task_note(&path, window, cx);
        match result {
            Ok(()) => self.status = SharedString::default(),
            Err(err) => self.fail("Could not update task", err, cx),
        }
        self.task_selection = Some(row);
        self.focus_tasks(window, cx);
        self.reveal_task_selection();
    }

    fn delete_task_row(
        &mut self,
        row: usize,
        target: TaskTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let TaskTarget { path, revision, marker } = target;
        let result = self.store.delete_task(&path, &revision, marker);
        self.update_task_note(&path, window, cx);
        match result {
            Ok(()) => self.status = SharedString::default(),
            Err(err) => self.fail("Could not delete task", err, cx),
        }
        self.task_selection = Some(row);
        self.focus_tasks(window, cx);
        self.reveal_task_selection();
    }

    fn toggle_task(
        &mut self,
        target: TaskTarget,
        checked: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let result = self
            .store
            .toggle_task(&target.path, &target.revision, target.marker, checked);
        self.update_task_note(&target.path, window, cx);
        match result {
            Ok(()) => {
                self.status = SharedString::default();
                true
            }
            Err(err) => {
                self.fail("Could not update task", err, cx);
                false
            }
        }
    }

    fn update_task_note(
        &mut self,
        path: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.current.as_deref() == Some(path) {
            if let Some(i) = self.store.index_of(path) {
                if self.loaded_revision.as_ref() != Some(&self.store.notes[i].revision) {
                    if self.dirty {
                        self.mark_external_conflict(path.to_path_buf());
                    } else {
                        let note = &self.store.notes[i];
                        self.loaded_revision = Some(note.revision.clone());
                        let content = note.content.clone();
                        if content.as_str() != self.editor.read(cx).value().as_str() {
                            self.editor.update(cx, |s, cx| s.set_value(content, window, cx));
                        }
                    }
                }
            } else if self.dirty {
                self.mark_external_conflict(path.to_path_buf());
            } else {
                self.close_note(window, cx);
            }
        }
        self.refresh_after_sync(cx);
    }

    // ---- rendering ----

    /// A context-menu entry that runs `f` on the app with a copy of `subject`.
    /// The menu's own handlers only get `&mut App`, hence the weak handle.
    fn menu_item<T: Clone + 'static>(
        app: &WeakEntity<Self>,
        subject: &T,
        label: &'static str,
        icon: IconName,
        f: fn(&mut Self, T, &mut Window, &mut Context<Self>),
    ) -> PopupMenuItem {
        let (app, subject) = (app.clone(), subject.clone());
        PopupMenuItem::new(label).icon(icon).on_click(move |_, window, cx| {
            let subject = subject.clone();
            app.update(cx, |this, cx| f(this, subject, window, cx)).ok();
        })
    }

    fn note_menu(menu: PopupMenu, app: &WeakEntity<Self>, path: &PathBuf) -> PopupMenu {
        menu.item(Self::menu_item(app, path, "Open", IconName::FileText, Self::open_note))
            .item(Self::menu_item(app, path, "Move to folder…", IconName::FolderInput, |this, p, w, cx| {
                this.pick_folder(Overlay::MoveTo, p, w, cx)
            }))
            .item(Self::menu_item(app, path, "Copy to folder…", IconName::Copy, |this, p, w, cx| {
                this.pick_folder(Overlay::CopyTo, p, w, cx)
            }))
            .item(Self::menu_item(app, path, "Duplicate", IconName::CopyPlus, |this, p, _, cx| {
                this.duplicate_note(p, cx)
            }))
            .separator()
            .item(Self::menu_item(app, path, "Delete", IconName::Trash, Self::delete_note))
    }

    fn folder_menu(menu: PopupMenu, app: &WeakEntity<Self>, folder: &String, synced: bool) -> PopupMenu {
        let menu = menu
            .item(Self::menu_item(app, folder, "New note here", IconName::FilePlus, Self::new_note_in))
            .item(Self::menu_item(app, folder, "New subfolder", IconName::FolderPlus, Self::new_subfolder))
            .item(Self::menu_item(app, folder, "Import files here", IconName::Import, Self::import_dialog));
        if synced {
            return menu;
        }
        menu.item(Self::menu_item(app, folder, "Rename…", IconName::Pencil, Self::rename_folder_prompt))
            .separator()
            .item(Self::menu_item(app, folder, "Delete folder", IconName::Trash, Self::delete_folder_now))
    }

    #[allow(clippy::too_many_arguments)]
    fn side_row(
        &self,
        id: impl Into<ElementId>,
        icon: IconName,
        label: String,
        count: Option<usize>,
        depth: usize,
        filter: Filter,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let theme = cx.theme();
        let selected = self.workspace == Workspace::Notes && self.filter == filter;
        let (hover, active, muted) = (theme.list_hover, theme.list_active, theme.muted_foreground);
        h_flex()
            .id(id)
            .h(px(32.))
            .pl(px(12. + 14. * depth as f32))
            .pr_3()
            .gap_2()
            .cursor_pointer()
            .when(selected, |el| el.bg(active))
            .hover(|el| el.bg(hover))
            .on_click(cx.listener(move |this, _, _, cx| this.set_filter(filter.clone(), cx)))
            .child(Icon::new(icon).small().text_color(muted))
            .child(div().flex_1().min_w_0().truncate().child(label))
            .children(count.map(|c| div().text_xs().text_color(muted).child(c.to_string())))
    }

    /// Make a sidebar row take notes, folders and Explorer files dropped on it,
    /// moving or importing them into `folder` ("" = top level).
    fn drop_target(row: Stateful<Div>, folder: String, cx: &mut Context<Self>) -> Stateful<Div> {
        let highlight = cx.theme().drop_target;
        let (for_notes, for_folders, for_files) = (folder.clone(), folder.clone(), folder);
        row.drag_over::<DraggedNote>(move |s, _, _, _| s.bg(highlight))
            .drag_over::<DraggedFolder>(move |s, _, _, _| s.bg(highlight))
            .drag_over::<ExternalPaths>(move |s, _, _, _| s.bg(highlight))
            .on_drop(cx.listener(move |this, d: &DraggedNote, window, cx| {
                this.move_note_to(d.path.clone(), for_notes.clone(), window, cx)
            }))
            .on_drop(cx.listener(move |this, d: &DraggedFolder, window, cx| {
                this.move_folder_to(d.folder.clone(), for_folders.clone(), window, cx)
            }))
            .on_drop(cx.listener(move |this, d: &ExternalPaths, window, cx| {
                this.import_paths(d.paths().to_vec(), for_files.clone(), window, cx)
            }))
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (bg, border, muted) = (theme.sidebar, theme.sidebar_border, theme.muted_foreground);
        let header = move |text: &'static str| {
            div()
                .px_3()
                .pt_3()
                .pb_1()
                .text_xs()
                .text_color(muted)
                .child(text)
        };

        let mut rows = v_flex().id("sidebar-rows").flex_1().min_h_0().overflow_y_scroll();
        let all = self.side_row(
            "all",
            IconName::Inbox,
            "All notes".to_string(),
            Some(self.store.note_count()),
            0,
            Filter::All,
            cx,
        );
        rows = rows.child(Self::drop_target(all, String::new(), cx));
        rows = rows.child(
            h_flex()
                .id("tasks")
                .h(px(32.))
                .px_3()
                .gap_2()
                .cursor_pointer()
                .when(self.workspace == Workspace::Tasks, |el| el.bg(cx.theme().list_active))
                .hover(|el| el.bg(cx.theme().list_hover))
                .child(Icon::new(IconName::Check).small().text_color(muted))
                .child(div().flex_1().child("Tasks"))
                .child(div().text_xs().text_color(muted).child(self.task_count(&TaskView::AllOpen).to_string()))
                .on_click(cx.listener(|this, _, window, cx| this.show_tasks(window, cx))),
        );
        rows = rows.child(header("FOLDERS"));
        if let Some(name) = self.store.synced_name().filter(|_| !self.synced_available) {
            rows = rows.child(
                h_flex().px_3().h(px(32.)).gap_2().text_color(muted)
                    .child("☁")
                    .child(div().flex_1().min_w_0().truncate().child(name.to_string()))
                    .child(div().text_xs().child("Unavailable")),
            );
        }
        for (i, folder) in self.folders.iter().enumerate() {
            let synced = self.synced_available && self.store.synced_name() == Some(folder.as_str());
            let depth = folder.matches('/').count();
            let name = folder.rsplit('/').next().unwrap_or(folder).to_string();
            let filter = Filter::Folder(folder.clone());
            let icon = if self.filter == filter { IconName::FolderOpen } else { IconName::Folder };
            let dragged = DraggedFolder { folder: folder.clone(), name: name.clone().into() };
            let row = self
                .side_row(("folder", i), icon, if synced { format!("☁  {name}") } else { name }, None, depth, filter, cx)
                .when(!synced, |row| {
                    row.on_drag(dragged, |d, _, _, cx| cx.new(|_| DragPreview(d.name.clone())))
                });
            let (app, menu_folder) = (cx.weak_entity(), folder.clone());
            rows = rows.child(
                Self::drop_target(row, folder.clone(), cx)
                    .context_menu(move |menu, _, _| Self::folder_menu(menu, &app, &menu_folder, synced)),
            );
        }
        rows = rows.child(header("TAGS"));
        for (i, (tag, count)) in self.tags.iter().enumerate() {
            rows = rows.child(self.side_row(
                ("tag", i),
                IconName::Hash,
                tag.clone(),
                Some(*count),
                0,
                Filter::Tag(tag.clone()),
                cx,
            ));
        }

        v_flex()
            .w(px(230.))
            .h_full()
            .flex_shrink_0()
            .bg(bg)
            .border_r_1()
            .border_color(border)
            .child(
                h_flex()
                    .p_2()
                    .gap_2()
                    .child(
                        Button::new("new-note")
                            .small()
                            .primary()
                            .icon(IconName::FilePlus)
                            .tooltip(self.tooltip("New note", "new_note"))
                            .on_click(cx.listener(|this, _, window, cx| this.new_note(window, cx))),
                    )
                    .child(
                        Button::new("new-folder")
                            .small()
                            .icon(IconName::FolderPlus)
                            .tooltip(self.tooltip("New folder", "new_folder"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.show_overlay(Overlay::NewFolder, window, cx)
                            })),
                    )
                    .child(
                        Button::new("import")
                            .small()
                            .icon(IconName::Import)
                            .tooltip(format!(
                                "{} — copies them into this folder",
                                self.tooltip("Import .md / .txt files", "import_files")
                            ))
                            .on_click(cx.listener(|this, _, window, cx| {
                                let folder = this.current_folder();
                                this.import_dialog(folder, window, cx)
                            })),
                    )
                    .child(
                        Button::new("find")
                            .small()
                            .icon(IconName::Search)
                            .tooltip(self.tooltip("Find a note by title or text", "quick_open"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.show_overlay(Overlay::Switcher, window, cx)
                            })),
                    ),
            )
            .child(rows)
            .child(self.render_update_footer(cx))
    }

    fn render_update_footer(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (border, muted, fg) = (theme.sidebar_border, theme.muted_foreground, theme.foreground);
        let version = format!("v{}", updater::CURRENT_VERSION);

        let body: AnyElement = match &self.update_state {
            UpdateState::Idle => h_flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(div().text_xs().text_color(muted).child(version))
                .child(
                    Button::new("check-updates")
                        .small()
                        .ghost()
                        .label("Check updates")
                        .tooltip("Check GitHub Releases for a newer version")
                        .on_click(cx.listener(|this, _, _, cx| this.check_for_updates(true, cx))),
                )
                .into_any_element(),
            UpdateState::Checking => h_flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(div().text_xs().text_color(muted).child(version))
                .child(div().px_2().text_xs().text_color(muted).child("Checking…"))
                .into_any_element(),
            UpdateState::UpToDate => h_flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(div().text_xs().text_color(muted).child(version))
                .child(
                    Button::new("check-updates")
                        .small()
                        .ghost()
                        .label("Up to date")
                        .tooltip("Check again")
                        .on_click(cx.listener(|this, _, _, cx| this.check_for_updates(true, cx))),
                )
                .into_any_element(),
            UpdateState::Available(info) => {
                let info_for_click = info.clone();
                let label = format!("Update to v{}", info.version);
                v_flex()
                    .gap_1()
                    .child(
                        Button::new("install-update")
                            .small()
                            .primary()
                            .w_full()
                            .label(label)
                            .tooltip("Download, verify SHA-256, and restart with the new version")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.install_update(info_for_click.clone(), cx)
                            })),
                    )
                    .into_any_element()
            }
            UpdateState::Installing(new_version) => div()
                .px_1()
                .py_1()
                .text_xs()
                .text_color(muted)
                .child(format!("Updating to v{new_version}…"))
                .into_any_element(),
            UpdateState::Error(err) => v_flex()
                .gap_1()
                .child(
                    div()
                        .px_1()
                        .text_xs()
                        .text_color(fg)
                        .truncate()
                        .child(err.clone()),
                )
                .child(
                    h_flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(div().text_xs().text_color(muted).child(version))
                        .child(
                            Button::new("retry-updates")
                                .small()
                                .ghost()
                                .label("Retry")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.check_for_updates(true, cx)
                                })),
                        ),
                )
                .into_any_element(),
        };

        let settings_btn = Button::new("open-settings")
            .small()
            .ghost()
            .selected(self.workspace == Workspace::Settings)
            .icon(IconName::Settings)
            .tooltip(self.tooltip("Settings", "open_settings"))
            .on_click(cx.listener(|this, _, window, cx| this.open_settings(window, cx)));

        div()
            .w_full()
            .flex_shrink_0()
            .border_t_1()
            .border_color(border)
            .px_2()
            .py_1()
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_1()
                    .child(div().flex_1().min_w_0().child(body))
                    .child(settings_btn),
            )
    }

    pub(crate) fn render_status(&self, cx: &App) -> Option<Div> {
        (!self.status.is_empty()).then(|| {
            div()
                .px_3()
                .py_1()
                .text_sm()
                .text_color(cx.theme().foreground)
                .child(self.status.clone())
        })
    }

    fn task_view_row(
        &self,
        id: ElementId,
        view: TaskView,
        label: String,
        count: usize,
        age: Option<String>,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let theme = cx.theme();
        let (active, hover, muted) = (theme.list_active, theme.list_hover, theme.muted_foreground);
        h_flex()
            .id(id)
            .w_full()
            .h(px(30.))
            .px_2()
            .gap_2()
            .rounded_md()
            .cursor_pointer()
            .when(self.task_view == view, |el| el.bg(active))
            .hover(|el| el.bg(hover))
            .on_click(
                cx.listener(move |this, _, window, cx| {
                    this.open_task_view(view.clone(), window, cx)
                }),
            )
            .child(div().flex_1().min_w_0().truncate().child(label))
            .children(age.map(|age| div().text_xs().text_color(muted).child(age)))
            .child(div().text_xs().text_color(muted).child(count.to_string()))
    }

    fn render_tasks(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (muted, active, hover, border, sidebar, overdue) = (
            theme.muted_foreground,
            theme.list_active,
            theme.list_hover,
            theme.border,
            theme.sidebar,
            theme.danger,
        );
        let today = SimpleDate::today();
        let list_note = match &self.task_view {
            TaskView::List(path) => self.store.index_of(path).map(|i| &self.store.notes[i]),
            _ => None,
        };
        let title = list_note.map_or(self.task_view.title(), |note| &note.title);
        let mut rail = v_flex()
            .id("task-views")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .gap_1()
            .p_2();
        for view in [
            TaskView::AllOpen,
            TaskView::Completed,
            TaskView::Dropped,
        ] {
            let label = view.title();
            let count = self.task_count(&view);
            if count > 0
                || self.task_view == view
                || !matches!(view, TaskView::Dropped)
            {
                rail = rail.child(self.task_view_row(
                    label.into(),
                    view,
                    label.to_owned(),
                    count,
                    None,
                    cx,
                ));
            }
        }
        rail = rail.child(
            div()
                .px_2()
                .pt_3()
                .text_xs()
                .text_color(muted)
                .child("NOTES"),
        );
        for i in self.store.task_notes() {
            let note = &self.store.notes[i];
            let count = Self::open_task_count(note);
            rail = rail.child(self.task_view_row(
                ("task-list", i).into(),
                TaskView::List(note.path.clone()),
                note.title.clone(),
                count,
                (count > 0).then(|| Self::task_list_age(note)).flatten(),
                cx,
            ));
        }

        let rows = self.task_rows();
        let mut up = vec![None; rows.len()];
        let mut down = vec![None; rows.len()];
        if self.task_view.can_reorder() {
            let mut previous = HashMap::new();
            for (i, (note, task)) in rows.iter().enumerate() {
                if let Some(list) = task.list_id
                    && let Some(j) = previous.insert((&note.path, list), i)
                {
                    up[i] = Some(j);
                    down[j] = Some(i);
                }
            }
        }
        let mut list = v_flex()
            .id("task-rows")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.tasks_scroll);
        let mut group = None;
        for (i, &(note, task)) in rows.iter().enumerate() {
            if !matches!(self.task_view, TaskView::List(_)) && group != Some(&note.path) {
                group = Some(&note.path);
                let group_label = if note.folder.is_empty() {
                    note.title.clone()
                } else {
                    format!("{} · {}", note.title, note.folder)
                };
                list = list.child(
                    div()
                        .px_4()
                        .pt_3()
                        .pb_1()
                        .text_xs()
                        .text_color(muted)
                        .child(group_label),
                );
            }
            let target = TaskTarget::new(note, task.marker.clone());
            let open_target = target.clone();
            let editing = self.task_edit.as_ref().is_some_and(|(edit, _)| {
                edit.path == target.path
                    && edit.marker == target.marker
                    && edit.revision == target.revision
            });
            let pill = |label: String, color| {
                div()
                    .px_2()
                    .py_0p5()
                    .rounded_md()
                    .border_1()
                    .border_color(border)
                    .text_xs()
                    .text_color(color)
                    .child(label)
            };
            let mut controls = h_flex().gap_1().flex_wrap().flex_shrink_0();
            if editing {
                controls = controls
                    .child(
                        Button::new("save-task-edit")
                            .small()
                            .ghost()
                            .label("Save")
                            .tooltip("Save task label (Enter)")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.finish_task_edit(true, true, window, cx)
                            })),
                    )
                    .child(
                        Button::new("cancel-task-edit")
                            .small()
                            .ghost()
                            .label("Cancel")
                            .tooltip("Cancel editing (Esc)")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.cancel_task_edit(window, cx)
                            })),
                    );
            } else {
                controls = controls
                    .child(
                        Button::new("open-task-note")
                            .small()
                            .ghost()
                            .label("Open")
                            .tooltip("Open note (Enter)")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_task(i, open_target.clone(), window, cx)
                            })),
                    )
                    .child(
                        Button::new("edit-task-label")
                            .small()
                            .ghost()
                            .label("Edit")
                            .tooltip("Edit task label (E or F2)")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.begin_task_edit(i, window, cx)
                            })),
                    );
                for (id, label, shortcut, partner) in [
                    ("move-up", "↑", "Move task up (Alt+Up)", up[i]),
                    ("move-down", "↓", "Move task down (Alt+Down)", down[i]),
                ] {
                    if let Some(j) = partner {
                        let target = target.clone();
                        let marker = rows[j].1.marker.clone();
                        controls = controls.child(
                            Button::new(id)
                                .small()
                                .ghost()
                                .label(label)
                                .tooltip(shortcut)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.move_task_row(i, target.clone(), marker.clone(), window, cx)
                                })),
                        );
                    }
                }
                let changes = match &self.task_view {
                    TaskView::List(_) | TaskView::AllOpen => vec![
                        (
                            "Drop",
                            "Drop task (X)",
                            TaskChange::Status(TaskStatus::Dropped),
                        ),
                        (
                            "Done",
                            "Mark done (Space)",
                            TaskChange::Status(TaskStatus::Done),
                        ),
                    ],
                    TaskView::Completed | TaskView::Dropped => vec![(
                        "Add back",
                        "Add back to open tasks (Space)",
                        TaskChange::Status(TaskStatus::Open),
                    )],
                };
                for (label, tooltip, change) in changes {
                    let target = target.clone();
                    controls = controls.child(
                        Button::new(label)
                            .small()
                            .ghost()
                            .label(label)
                            .tooltip(tooltip)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.change_task_row(i, target.clone(), change, window, cx)
                            })),
                    );
                }
                if matches!(self.task_view, TaskView::Dropped) {
                    let target = target.clone();
                    controls = controls.child(
                        Button::new("Delete")
                            .small()
                            .ghost()
                            .label("Delete")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.delete_task_row(i, target.clone(), window, cx)
                            })),
                    );
                }
            }
            list = list.child(
                h_flex()
                    .id(("task", i))
                    .items_center()
                    .flex_wrap()
                    .gap_2()
                    .px_4()
                    .py_2()
                    .border_b_1()
                    .border_color(border)
                    .when(self.task_selection == Some(i), |el| el.bg(active))
                    .hover(|el| el.bg(hover))
                    .child(
                        v_flex()
                            .id("open-task")
                            .flex_1()
                            .min_w(px(150.))
                            .gap_1()
                            .when(!editing, |el| {
                                el.cursor_pointer().on_click(cx.listener(
                                    move |this, event: &ClickEvent, window, cx| {
                                        if event.click_count() >= 2 {
                                            this.begin_task_edit(i, window, cx);
                                        } else {
                                            this.task_selection = Some(i);
                                            this.focus_tasks(window, cx);
                                            cx.notify();
                                        }
                                    },
                                ))
                            })
                            .when(!editing, |el| {
                                el.child(
                                    div()
                                        .when(task.checked, |el| el.text_color(muted))
                                        .child(task.label.clone()),
                                )
                            })
                            .when(editing, |el| {
                                el.child(Input::new(&self.task_edit_input).small())
                            })
                            .child(
                                h_flex()
                                    .gap_1()
                                    .flex_wrap()
                                    .children(task.due.map(|date| {
                                        pill(
                                            format!("Due {}", date.format()),
                                            if date < today { overdue } else { muted },
                                        )
                                    })),
                            ),
                    )
                    .child(controls),
            );
        }

        let mut header = h_flex()
            .p_3()
            .gap_2()
            .child(
                Button::new("tasks-toggle-sidebar")
                    .small()
                    .ghost()
                    .icon(IconName::PanelLeft)
                    .selected(self.show_sidebar)
                    .tooltip("Folders panel (Ctrl+B)")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_sidebar = !this.show_sidebar;
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title.to_owned()),
            );
        if let Some(note) = list_note {
            let path = note.path.clone();
            header = header
                .children(Self::task_list_age(note).map(|age| {
                    div()
                        .text_xs()
                        .text_color(muted)
                        .child(format!("Edited {age} ago"))
                }))
                .child(
                    Button::new("edit-task-list")
                        .small()
                        .ghost()
                        .label("Edit Markdown")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.edit_task_list(path.clone(), window, cx)
                        })),
                );
        }
        if matches!(self.task_view, TaskView::Dropped) && !rows.is_empty() {
            if self.confirm_clear_dropped {
                header = header
                    .child(Button::new("confirm-clear-dropped").small().ghost().label("Confirm clear")
                        .on_click(cx.listener(|this, _, window, cx| {
                            match this.store.purge_dropped_tasks() {
                                Ok(_) => {
                                    this.status = SharedString::default();
                                }
                                Err(err) => this.fail("Could not clear dropped tasks", err, cx),
                            }
                            if let Some(path) = this.current.clone() {
                                this.update_task_note(&path, window, cx);
                            } else {
                                this.refresh_after_sync(cx);
                            }
                            this.confirm_clear_dropped = false;
                            cx.notify();
                        })))
                    .child(Button::new("cancel-clear-dropped").small().ghost().label("Cancel")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.confirm_clear_dropped = false;
                            cx.notify();
                        })));
            } else {
                header = header.child(Button::new("clear-dropped").small().ghost().label("Clear dropped")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.confirm_clear_dropped = true;
                        cx.notify();
                    })));
            }
        }

        h_flex()
            .id("tasks-pane")
            .flex_1()
            .min_w_0()
            .h_full()
            .track_focus(&self.tasks_focus)
            .on_key_down(cx.listener(Self::on_task_key))
            .child(
                v_flex()
                    .w(px(220.))
                    .flex_shrink_0()
                    .h_full()
                    .bg(sidebar)
                    .border_r_1()
                    .border_color(border)
                    .child(
                        h_flex()
                            .p_2()
                            .gap_1()
                            .child(
                                Button::new("back-to-notes")
                                    .small()
                                    .ghost()
                                    .label("Back to Notes")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.cancel_task_edit(window, cx);
                                        this.workspace = Workspace::Notes;
                                        if this.current.is_some() && this.preview.is_none() {
                                            this.focus_editor(window, cx);
                                        } else {
                                            this.search.update(cx, |s, cx| s.focus(window, cx));
                                        }
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(rail),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(header)
                    .when(matches!(self.task_view, TaskView::List(_) | TaskView::AllOpen), |el| {
                        el.child(div().px_4().pb_3().child(Input::new(&self.task_input)))
                    })
                    .children(self.render_status(cx))
                    .when(rows.is_empty(), |el| {
                        let message = match self.task_view {
                            TaskView::Completed => "No completed tasks yet.",
                            TaskView::Dropped => "No dropped tasks.",
                            _ => "No open tasks.",
                        };
                        el.child(div().px_4().py_2().text_color(muted).child(message))
                    })
                    .child(list),
            )
    }

    fn render_list(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let list = uniform_list(
            "notes",
            self.hits.len(),
            cx.processor(|this, range: Range<usize>, _window, cx| {
                let theme = cx.theme();
                let (hover, active, muted, border) = (
                    theme.list_hover,
                    theme.list_active,
                    theme.muted_foreground,
                    theme.border,
                );
                let mut rows = Vec::new();
                for ix in range {
                    let Some(hit) = this.hits.get(ix) else { continue };
                    let note = &this.store.notes[hit.index];
                    let path = note.path.clone();
                    let selected = this.current.as_ref() == Some(&path);
                    let second = if !hit.snippet.is_empty() {
                        hit.snippet.clone()
                    } else if !note.folder.is_empty() {
                        note.folder.clone()
                    } else {
                        let first = note.content.lines().find(|l| !l.trim().is_empty());
                        first.unwrap_or("").trim().chars().take(160).collect()
                    };
                    let (open_path, menu_path) = (path.clone(), path.clone());
                    let dragged = DraggedNote { path: path.clone(), title: note.title.clone().into() };
                    let app = cx.weak_entity();
                    rows.push(
                        v_flex()
                            .id(ix)
                            .w_full()
                            .h(px(58.))
                            .px_3()
                            .justify_center()
                            .border_b_1()
                            .border_color(border)
                            .cursor_pointer()
                            .when(selected, |el| el.bg(active))
                            .hover(|el| el.bg(hover))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let query = this.search.read(cx).value().to_string();
                                this.open_hit(open_path.clone(), query, window, cx)
                            }))
                            .on_drag(dragged, |d, _, _, cx| {
                                cx.new(|_| DragPreview(d.title.clone()))
                            })
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        div()
                                            .truncate()
                                            .font_weight(FontWeight::MEDIUM)
                                            .child(note.title.clone()),
                                    )
                                    .when(is_txt(&path), |el| el.child(txt_marker(muted))),
                            )
                            .child(div().truncate().text_xs().text_color(muted).child(second))
                            .context_menu(move |menu, _, _| Self::note_menu(menu, &app, &menu_path)),
                    );
                }
                rows
            }),
        )
        .flex_1()
        .min_h_0();

        v_flex()
            .w(px(300.))
            .h_full()
            .flex_shrink_0()
            .border_r_1()
            .border_color(border)
            .child(div().p_2().child(
                Input::new(&self.search)
                    .prefix(Icon::new(IconName::Search).small().text_color(muted))
                    .cleanable(true),
            ))
            .child(if self.hits.is_empty() {
                div()
                    .p_3()
                    .text_sm()
                    .text_color(muted)
                    .child("No notes here.")
                    .into_any_element()
            } else {
                list.into_any_element()
            })
    }

    /// Panel toggles, the note title and its actions.
    fn render_toolbar(&self, has_note: bool, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let markdown = self.current.as_deref().is_some_and(is_markdown);
        h_flex()
            .p_2()
            .gap_2()
            .child(
                Button::new("toggle-sidebar")
                    .small()
                    .ghost()
                    .selected(self.show_sidebar)
                    .icon(IconName::PanelLeft)
                    .tooltip(self.tooltip("Folders panel", "toggle_sidebar"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_sidebar = !this.show_sidebar;
                        this.persist_panel_state(cx);
                        cx.notify();
                    })),
            )
            .child(
                Button::new("toggle-list")
                    .small()
                    .ghost()
                    .selected(self.show_list)
                    .icon(IconName::FileText)
                    .tooltip(self.tooltip("Note list", "toggle_list"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_list = !this.show_list;
                        this.persist_panel_state(cx);
                        cx.notify();
                    })),
            )
            .child(div().flex_1().min_w_0().when(has_note, |el| el.child(Input::new(&self.title))))
            .when(self.return_to_tasks.is_some(), |el| {
                el.child(
                    Button::new("back-to-tasks")
                        .small()
                        .ghost()
                        .label("Back to Tasks")
                        .on_click(cx.listener(|this, _, window, cx| this.show_tasks(window, cx))),
                )
            })
            .when(has_note && self.preview.is_none(), |el| {
                el.child(
                    Button::new("make-task")
                        .small()
                        .ghost()
                        .icon(IconName::Check)
                        .label("Make tasks")
                        .tooltip("Create a task from each selected line")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.edit_lines(edit::make_task, window, cx);
                            this.focus_editor(window, cx);
                        })),
                )
            })
            .when(has_note && markdown, |el| {
                el.child(
                    Button::new("preview")
                        .small()
                        .ghost()
                        .selected(self.preview.is_some())
                        .icon(if self.preview.is_some() { IconName::EyeOff } else { IconName::Eye })
                        .tooltip(self.tooltip("Markdown preview", "toggle_preview"))
                        .on_click(
                            cx.listener(|this, _, window, cx| this.toggle_preview(window, cx)),
                        ),
                )
            })
            .when(has_note, |el| {
                el.child(
                    Button::new("move")
                        .small()
                        .ghost()
                        .icon(IconName::FolderInput)
                        .tooltip("Move to folder…")
                        .on_click(cx.listener(|this, _, window, cx| {
                            if let Some(path) = this.current.clone() {
                                this.pick_folder(Overlay::MoveTo, path, window, cx)
                            }
                        })),
                )
                .child(
                    Button::new("duplicate")
                        .small()
                        .ghost()
                        .icon(IconName::CopyPlus)
                        .tooltip("Duplicate note")
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(path) = this.current.clone() {
                                this.duplicate_note(path, cx)
                            }
                        })),
                )
                .child(
                    Button::new("delete")
                        .small()
                        .ghost()
                        .icon(IconName::Trash)
                        .tooltip("Delete note (moves it to .trash)")
                        .on_click(cx.listener(|this, _, window, cx| {
                            if let Some(path) = this.current.clone() {
                                this.delete_note(path, window, cx)
                            }
                        })),
                )
            })
            .child(
                Button::new("zen")
                    .small()
                    .ghost()
                    .icon(IconName::Maximize)
                    .tooltip(self.tooltip("Zen mode", "toggle_zen"))
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_zen(window, cx))),
            )
    }

    fn toggle_zen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.workspace != Workspace::Notes {
            return;
        }
        self.zen = !self.zen;
        if self.current.is_some() {
            self.focus_editor(window, cx);
        }
        cx.notify();
    }

    fn render_conflict(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        v_flex()
            .px_3()
            .py_2()
            .gap_1()
            .bg(cx.theme().danger.opacity(0.12))
            .child(div().text_sm().child("This note changed on disk while you had unsaved edits."))
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_1()
                    .child(
                        Button::new("conflict-reload")
                            .small()
                            .label("Reload from disk")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.reload_conflicted_note(window, cx);
                            })),
                    )
                    .child(
                        Button::new("conflict-overwrite")
                            .small()
                            .label("Keep mine")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.overwrite_conflicted_note(window, cx);
                            })),
                    )
                    .child(
                        Button::new("conflict-copy")
                            .small()
                            .label("Save conflict copy")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.save_conflict_copy(window, cx);
                            })),
                    ),
            )
    }

    fn render_editor(&mut self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let muted = cx.theme().muted_foreground;
        let conflicted = self.external_conflict.is_some() && self.external_conflict == self.current;
        let note = self
            .current
            .as_ref()
            .and_then(|p| self.store.index_of(p))
            .map(|i| &self.store.notes[i]);
        let column = v_flex()
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .when(!self.zen, |el| el.child(self.render_toolbar(note.is_some(), cx)))
            .children(self.render_status(cx))
            .when(conflicted, |el| el.child(self.render_conflict(cx)))
            .when(self.zen, |el| {
                el.child(
                    div().absolute().top_1().right_4().child(
                        Button::new("exit-zen")
                            .xsmall()
                            .ghost()
                            .icon(IconName::Minimize)
                            .tooltip(self.tooltip("Exit zen", "toggle_zen"))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.toggle_zen(window, cx)),
                            ),
                    ),
                )
            });
        if self.current.is_none() {
            let empty_hint = match shortcuts::primary_hint(&self.settings, "new_note") {
                Some(key) => format!("Select a note, or press {key} to create one."),
                None => "Select a note, or create a new one from the sidebar.".to_string(),
            };
            return column.child(
                v_flex()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .gap_3()
                    .text_color(muted)
                    .child(Icon::new(IconName::FileText).size(px(56.)).text_color(muted))
                    .child(empty_hint),
            );
        }
        let info = note.map(|note| {
            h_flex()
                .gap_3()
                .child(
                    h_flex()
                        .gap_1()
                        .child(Icon::new(IconName::Folder).small().text_color(muted))
                        .child(if note.folder.is_empty() { "Notes" } else { note.folder.as_str() }.to_string()),
                )
                .children(note.tags.iter().map(|tag| format!("#{tag}")))
                .when(is_txt(&note.path), |el| el.child(txt_marker(muted)))
        });
        let body = if !conflicted && let (Some(note), Some(preview)) = (note, &mut self.preview) {
            if preview.source != note.content {
                preview.source.clone_from(&note.content);
                preview.state.update(cx, |state, cx| state.set_text(&preview.source, cx));
            }
            let state = preview.state.read(cx);
            let list = state.list_state().clone();
            let item_count = list.item_count();
            let scroll_top = list.logical_scroll_top();
            // The old parse can stay on screen while a large update parses.
            let current_source = state.rendered_text().source() == note.content;
            let path = note.path.clone();
            let revision = note.revision.clone();
            let app = cx.weak_entity();
            div()
                .flex_1()
                .min_h_0()
                .p_4()
                // TextView resets its list during layout if the block count changes.
                .with_dynamic_prepaint_order(move |_, _| {
                    if list.item_count() != item_count {
                        list.scroll_to(scroll_top);
                    }
                    [0].into_iter().collect()
                })
                .id("preview")
                .child(
                    TextView::new(&preview.state)
                        .scrollable(true)
                        .selectable(true)
                        .when(current_source, |view| {
                            view.on_task_toggle(move |event, window, cx| {
                                let target = TaskTarget {
                                    path: path.clone(),
                                    revision: revision.clone(),
                                    marker: event.marker_range(),
                                };
                                app.update(cx, |this, cx| {
                                    if this.preview.is_some()
                                        && this.workspace == Workspace::Notes
                                        && this.current.as_ref() == Some(&target.path)
                                    {
                                        this.toggle_task(target, event.checked(), window, cx);
                                    }
                                })
                                .ok();
                            })
                        }),
                )
                .into_any_element()
        } else {
            div()
                .key_context("NoteEditor")
                .on_action(cx.listener(|this, _: &MoveLinesUp, window, cx| {
                    this.edit_lines(edit::move_lines_up, window, cx)
                }))
                .on_action(cx.listener(|this, _: &MoveLinesDown, window, cx| {
                    this.edit_lines(edit::move_lines_down, window, cx)
                }))
                .on_action(cx.listener(|this, _: &CopyLinesUp, window, cx| {
                    this.edit_lines(|t, s| Some(edit::copy_lines(t, s, true)), window, cx)
                }))
                .on_action(cx.listener(|this, _: &CopyLinesDown, window, cx| {
                    this.edit_lines(|t, s| Some(edit::copy_lines(t, s, false)), window, cx)
                }))
                .on_action(cx.listener(|this, _: &DeleteLines, window, cx| {
                    this.edit_lines(|t, s| Some(edit::delete_lines(t, s)), window, cx)
                }))
                .on_action(cx.listener(|this, _: &InsertLineBelow, window, cx| {
                    this.edit_lines(|t, s| Some(edit::insert_line(t, s, false)), window, cx)
                }))
                .on_action(cx.listener(|this, _: &InsertLineAbove, window, cx| {
                    this.edit_lines(|t, s| Some(edit::insert_line(t, s, true)), window, cx)
                }))
                .on_action(cx.listener(|this, _: &SelectLines, _, cx| {
                    this.select_in_editor(|t, s| Some(edit::select_lines(t, s)), false, cx)
                }))
                .on_action(cx.listener(|this, _: &SelectNext, _, cx| {
                    this.select_in_editor(edit::next_occurrence, true, cx)
                }))
                .flex_1()
                .min_h_0()
                .when(!self.zen, |el| el.p_2())
                .child(
                    Editor::new(&self.editor)
                        .h_full()
                        .bordered(!self.zen)
                        .text_size(px(self.settings.editor.font_size as f32)),
                )
                .into_any_element()
        };
        column
            .when(!self.zen, |el| {
                el.children(info.map(|info| {
                    div().px_3().pb_1().text_xs().text_color(muted).child(info)
                }))
            })
            .child(body)
    }

    fn render_overlay(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (backdrop, panel_bg, border, active, muted) = (
            theme.overlay,
            theme.popover,
            theme.border,
            theme.list_active,
            theme.muted_foreground,
        );
        let mut results = v_flex();
        for (row, &i) in self.overlay_items.iter().take(OVERLAY_ROWS).enumerate() {
            // A switcher row is a note, a picker row a folder.
            let (title, detail) = if self.overlay == Overlay::Switcher {
                let note = &self.store.notes[i];
                let snippet = self.overlay_snips.get(row).filter(|s| !s.is_empty());
                (note.title.clone(), snippet.unwrap_or(&note.folder).clone())
            } else {
                (folder_label(&self.folder_choices[i]).to_string(), String::new())
            };
            results = results.child(
                h_flex()
                    .id(("switch", row))
                    .w_full()
                    .h(px(30.))
                    .px_3()
                    .gap_3()
                    .cursor_pointer()
                    .when(row == self.overlay_sel, |el| el.bg(active))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.overlay_sel = row;
                        this.confirm_overlay(window, cx);
                    }))
                    .child(div().truncate().child(title))
                    .child(div().truncate().text_xs().text_color(muted).child(detail)),
            );
        }
        div()
            .id("backdrop")
            .absolute()
            .inset_0()
            .bg(backdrop)
            .flex()
            .items_start()
            .justify_center()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    cx.stop_propagation();
                    this.close_overlay(window, cx)
                }),
            )
            .child(
                v_flex()
                    .key_context("Overlay")
                    .on_action(cx.listener(|this, _: &OverlayUp, _, cx| this.move_overlay_sel(-1, cx)))
                    .on_action(cx.listener(|this, _: &OverlayDown, _, cx| this.move_overlay_sel(1, cx)))
                    .on_action(cx.listener(|this, _: &OverlayClose, window, cx| {
                        this.close_overlay(window, cx)
                    }))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .mt(px(90.))
                    .w(px(560.))
                    .bg(panel_bg)
                    .border_1()
                    .border_color(border)
                    .rounded_lg()
                    .shadow_lg()
                    .overflow_hidden()
                    .child(div().p_2().child(Input::new(&self.overlay_input)))
                    .child(results),
            )
    }
}

impl Render for NotesApp {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (bg, fg) = (theme.background, theme.foreground);
        h_flex()
            .relative()
            .size_full()
            .items_start()
            .bg(bg)
            .text_color(fg)
            .text_sm()
            .on_action(cx.listener(|this, _: &OpenSettings, window, cx| {
                this.open_settings(window, cx)
            }))
            .on_action(cx.listener(|this, _: &OpenTasks, window, cx| {
                this.show_tasks(window, cx)
            }))
            .on_action(cx.listener(|this, _: &QuickOpen, window, cx| {
                this.show_overlay(Overlay::Switcher, window, cx)
            }))
            .on_action(cx.listener(|this, _: &NewNote, window, cx| this.new_note(window, cx)))
            .on_action(cx.listener(|this, _: &NewFolder, window, cx| {
                this.show_overlay(Overlay::NewFolder, window, cx)
            }))
            .on_action(cx.listener(|this, _: &GoToLine, window, cx| {
                this.show_overlay(Overlay::GoToLine, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ImportFiles, window, cx| {
                let folder = this.current_folder();
                this.import_dialog(folder, window, cx)
            }))
            .on_action(cx.listener(|this, _: &TogglePreview, window, cx| {
                this.toggle_preview(window, cx)
            }))
            .on_drop(cx.listener(|this, d: &ExternalPaths, window, cx| {
                let folder = this.current_folder();
                this.import_paths(d.paths().to_vec(), folder, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SaveNow, _, cx| {
                this.dirty = this.current.is_some();
                this.flush_save(cx);
            }))
            .on_action(cx.listener(|this, _: &CloseNote, window, cx| this.close_note(window, cx)))
            .on_action(cx.listener(|this, _: &QuitApp, _, cx| {
                this.quit(cx);
            }))
            .on_action(cx.listener(|this, _: &OpenSettings, window, cx| {
                this.open_settings(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| {
                this.show_sidebar = !this.show_sidebar || this.zen;
                this.zen = false;
                this.persist_panel_state(cx);
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ToggleList, _, cx| {
                this.show_list = !this.show_list || this.zen;
                this.zen = false;
                this.persist_panel_state(cx);
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ToggleZen, window, cx| this.toggle_zen(window, cx)))
            .on_action(|_: &ToggleFullscreen, window, _| window.toggle_fullscreen())
            .when(self.show_sidebar && !self.zen, |el| {
                el.child(self.render_sidebar(cx))
            })
            .when(
                self.show_list && !self.zen && self.workspace == Workspace::Notes,
                |el| el.child(self.render_list(cx)),
            )
            .when(self.workspace == Workspace::Tasks, |el| {
                el.child(self.render_tasks(cx))
            })
            .when(self.workspace == Workspace::Settings, |el| {
                el.child(self.render_settings(cx))
            })
            .when(self.workspace == Workspace::Notes, |el| {
                el.child(self.render_editor(cx))
            })
            .when(self.overlay != Overlay::None, |el| el.child(self.render_overlay(cx)))
    }
}

fn is_markdown(path: &Path) -> bool {
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case("md"))
}

fn is_txt(path: &Path) -> bool {
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case("txt"))
}

/// Small marker that tells a `.txt` note from a same-named `.md` note.
fn txt_marker(color: Hsla) -> Div {
    div().text_xs().text_color(color).child("txt")
}

fn folder_label(folder: &str) -> &str {
    if folder.is_empty() { "Notes (top level)" } else { folder }
}

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

/// Where `path` ends up when the folder `old` is renamed or moved to `new`.
fn rebase_folder(path: &str, old: &str, new: &str) -> Option<String> {
    if path == old {
        return Some(new.to_string());
    }
    let rest = path.strip_prefix(old)?;
    rest.starts_with('/').then(|| format!("{new}{rest}"))
}

fn apply_theme_preference(pref: ThemePreference, window: &mut Window, cx: &mut App) {
    match pref {
        ThemePreference::System => Theme::sync_system_appearance(Some(window), cx),
        ThemePreference::Light => Theme::change(ThemeMode::Light, Some(window), cx),
        ThemePreference::Dark => Theme::change(ThemeMode::Dark, Some(window), cx),
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Args {
    notes_dir: Option<PathBuf>,
    wait_pid: Option<u32>,
    minimized: bool,
    no_tray: bool,
    quit: bool,
    quit_all: bool,
}

impl Args {
    fn parse() -> std::result::Result<Self, String> {
        Self::parse_from(std::env::args_os().skip(1))
    }

    fn parse_from(
        args: impl IntoIterator<Item = impl Into<OsString>>,
    ) -> std::result::Result<Self, String> {
        let mut notes_dir = None;
        let mut wait_pid = None;
        let (mut minimized, mut no_tray, mut quit, mut quit_all) = (false, false, false, false);
        let mut positional_only = false;
        let mut iter = args.into_iter();
        while let Some(arg) = iter.next() {
            let arg = arg.into();
            match (positional_only, arg.to_str()) {
                (false, Some("--")) => positional_only = true,
                (false, Some("--minimized")) => minimized = true,
                (false, Some("--no-tray")) => no_tray = true,
                (false, Some("--quit")) => quit = true,
                (false, Some("--quit-all")) => quit_all = true,
                (false, Some("--wait-pid")) => {
                    let pid_arg = iter
                        .next()
                        .ok_or_else(|| "missing value for --wait-pid".to_string())?
                        .into();
                    let pid = pid_arg
                        .to_str()
                        .and_then(|s| s.parse::<u32>().ok())
                        .ok_or_else(|| {
                            format!("invalid --wait-pid value {}", pid_arg.to_string_lossy())
                        })?;
                    wait_pid = Some(pid);
                }
                (false, _) if arg.to_string_lossy().starts_with("--") => {
                    return Err(format!("unknown option {}", arg.to_string_lossy()));
                }
                _ => {
                    if notes_dir.replace(PathBuf::from(arg)).is_some() {
                        return Err("expected at most one notes directory".into());
                    }
                }
            }
        }
        Ok(Self {
            notes_dir,
            wait_pid,
            minimized,
            no_tray,
            quit,
            quit_all,
        })
    }
}

fn tray_folder_name(root: &Path, key: &str) -> Option<String> {
    (key != single::instance_key(&settings::default_notes_dir())).then(|| {
        root.file_name()
            .or_else(|| Path::new(key).file_name())
            .unwrap_or(root.as_os_str())
            .to_string_lossy()
            .into_owned()
    })
}

pub(crate) fn effective_tray(settings: TraySettings, no_tray: bool) -> bool {
    settings.tray_enabled && !no_tray
}

fn main() {
    let args = Args::parse().unwrap_or_else(|err| {
        eprintln!(
            "notes: {err}\nUsage: notes [--minimized] [--no-tray] [--quit] [--quit-all] [--] [NOTES_DIR]"
        );
        std::process::exit(2);
    });
    if let Some(pid) = args.wait_pid {
        updater::wait_for_pid_exit(pid);
    }
    updater::cleanup_after_update();

    if args.quit_all {
        single::quit_all();
        return;
    }

    let loaded = settings::load();
    let root = loaded.settings.effective_notes_dir(args.notes_dir.as_deref());
    let notes_arg = args.notes_dir;
    let title = format!("Notes — {}", root.display());
    if args.quit {
        single::quit_existing(&root, &title);
        return;
    }
    let single::AcquireResult::Acquired(instance_guard) =
        single::acquire_or_activate(&root, &title, args.minimized)
    else {
        return;
    };

    let settings = loaded.settings;
    let settings_path = loaded.path;
    let settings_warning = loaded.warning;
    let icon_visible = effective_tray(settings.tray, args.no_tray);
    let key = single::instance_key(&root);
    let folder_name = tray_folder_name(&root, &key);
    let (tray, commands) = tray::start(key, folder_name.as_deref(), settings.tray, icon_visible)
        .expect("failed to start the Windows tray and instance handler");
    let store = Store::open_with_sync(root.clone(), settings.synced_folder.clone())
        .unwrap_or_else(|e| panic!("cannot open notes folder {}: {e}", root.display()));

    // The bundled icon set is needed by the editor's find/replace panel.
    let app = gpui_kit::application().with_assets(AppAssets);
    app.run(move |cx| {
        gpui_kit::init(cx);
        shortcuts::bind_fixed_keys(cx);
        let mut keymap = KeymapTracker::default();
        keymap.apply(&settings, cx);

        let options = WindowOptions {
            show: !args.minimized,
            focus: !args.minimized,
            window_bounds: Some(WindowBounds::Maximized(Bounds::centered(
                None,
                size(px(1200.), px(760.)),
                cx,
            ))),
            titlebar: Some(TitlebarOptions {
                title: Some(title.clone().into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let theme_pref = settings.appearance.theme;
        gpui_kit::open_window(options, cx, move |window, cx| {
            apply_theme_preference(theme_pref, window, cx);
            let handle = window
                .window_handle()
                .expect("could not get the Notes window handle");
            let RawWindowHandle::Win32(handle) = handle.as_raw() else {
                unreachable!("Notes requires a Win32 window");
            };
            let hwnd = handle.hwnd.get();
            let controller = Arc::new(WindowController::new(hwnd));
            tray.subclass_main_window(hwnd)
                .expect("could not attach Notes window controls");
            tray.set_main_hwnd(hwnd);
            if args.minimized && !icon_visible {
                let controller = controller.clone();
                cx.foreground_executor()
                    .spawn(async move { controller.show_minimized_on_taskbar() })
                    .detach();
            }
            let desktop = Desktop {
                no_tray: args.no_tray,
                allow_quit: false,
                instance_guard,
                tray,
                controller,
            };
            let app = cx.new(|cx| {
                NotesApp::new(
                    store,
                    notes_arg,
                    settings,
                    settings_path,
                    settings_warning,
                    keymap,
                    desktop,
                    commands,
                    window,
                    cx,
                )
            });
            let app_weak = app.downgrade();
            window.on_window_should_close(cx, move |_, cx| {
                app_weak.update(cx, NotesApp::should_close).unwrap_or(true)
            });
            app
        })
        .expect("failed to open window");
        cx.on_window_closed(|cx, _| cx.quit()).detach();
    });
}

#[cfg(test)]
mod args_tests {
    use super::Args;
    use std::path::PathBuf;

    #[test]
    fn defaults_to_no_explicit_notes_dir() {
        let args = Args::parse_from(std::iter::empty::<&str>()).unwrap();
        assert_eq!(args.notes_dir, None);
        assert_eq!(args.wait_pid, None);
        assert!(!args.minimized && !args.no_tray && !args.quit && !args.quit_all);
    }

    #[test]
    fn accepts_every_flag_combination_and_flag_order() {
        let flags = ["--minimized", "--no-tray", "--quit", "--quit-all"];
        for combination in 0..(1 << flags.len()) {
            let enabled = |index: usize| combination & (1 << index) != 0;
            let selected = flags.into_iter().enumerate().filter_map(|(index, flag)| {
                enabled(index).then_some(flag)
            });
            let expected = Args {
                notes_dir: Some(PathBuf::from("My Notes")),
                wait_pid: None,
                minimized: enabled(0),
                no_tray: enabled(1),
                quit: enabled(2),
                quit_all: enabled(3),
            };
            assert_eq!(
                Args::parse_from(selected.clone().chain(["My Notes"])).unwrap(),
                expected,
            );
            assert_eq!(
                Args::parse_from(["My Notes"].into_iter().chain(selected.rev())).unwrap(),
                expected,
            );
        }
    }

    #[test]
    fn parses_wait_pid_flag() {
        let args = Args::parse_from(["--wait-pid", "4321", "My Notes"]).unwrap();
        assert_eq!(args.wait_pid, Some(4321));
        assert_eq!(args.notes_dir, Some(PathBuf::from("My Notes")));
        assert!(Args::parse_from(["--wait-pid"]).is_err());
        assert!(Args::parse_from(["--wait-pid", "abc"]).is_err());
    }

    #[test]
    fn double_dash_makes_flags_positional() {
        let args = Args::parse_from(["--minimized", "--", "--no-tray"]).unwrap();
        assert_eq!(args.notes_dir, Some(PathBuf::from("--no-tray")));
        assert!(args.minimized);
        assert!(!args.no_tray);
        assert_eq!(Args::parse_from(["--"]).unwrap().notes_dir, None);
    }

    #[test]
    fn rejects_unknown_options_and_extra_directories() {
        assert!(Args::parse_from(["--unknown"]).unwrap_err().contains("--unknown"));
        assert!(Args::parse_from(["My Notes", "--unknown"]).unwrap_err().contains("--unknown"));
        assert!(Args::parse_from(["one", "two"]).is_err());
        assert!(Args::parse_from(["one", "--", "--no-tray"]).is_err());
    }
}
