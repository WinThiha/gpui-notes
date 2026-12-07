//! Settings workspace UI: General, Appearance, Editor, and Shortcuts (with
//! interactive keystroke / 2-key chord recorder and conflict resolution).

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::Input;
use gpui_kit::component::{ActiveTheme, Disableable, Icon, Selectable, Sizable, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;

use crate::settings::{
    AUTOSAVE_PRESETS_MS, CloseAction, MAX_BINDINGS_PER_ACTION, MAX_FONT_SIZE, MIN_FONT_SIZE,
    MinimizeAction, RelaunchAction, ThemePreference, TrayClick, default_notes_dir,
    is_startup_enabled,
};
use crate::shortcuts::{
    BUILTIN_SHORTCUTS, SHORTCUTS, ShortcutCategory, ShortcutConflict, active_bindings,
    find_conflicts, format_binding, is_customized, keystroke_to_stroke, remove_binding,
    reset_all_shortcuts, reset_shortcut, set_binding, validate_sequence,
};
use crate::updater::CURRENT_VERSION;
use crate::{DriveSyncStatus, NotesApp, UpdateState, effective_tray};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SettingsTab {
    #[default]
    General,
    Appearance,
    Editor,
    Shortcuts,
}

impl SettingsTab {
    pub const ALL: [Self; 4] = [
        Self::General,
        Self::Appearance,
        Self::Editor,
        Self::Shortcuts,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Appearance => "Appearance",
            Self::Editor => "Editor",
            Self::Shortcuts => "Shortcuts",
        }
    }
}

#[derive(Clone, Debug)]
pub struct ShortcutRecorder {
    pub action_id: &'static str,
    /// `Some(idx)` replaces an existing binding slot; `None` appends a new alias.
    pub slot: Option<usize>,
    pub strokes: Vec<String>,
    pub error: Option<String>,
    pub conflicts: Vec<ShortcutConflict>,
}

impl ShortcutRecorder {
    pub fn new(action_id: &'static str, slot: Option<usize>) -> Self {
        Self {
            action_id,
            slot,
            strokes: Vec::new(),
            error: None,
            conflicts: Vec::new(),
        }
    }

    pub fn preview_binding(&self) -> Option<String> {
        (!self.strokes.is_empty()).then(|| self.strokes.join(" "))
    }
}

impl NotesApp {
    pub(crate) fn start_recording_shortcut(
        &mut self,
        action_id: &'static str,
        slot: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.recorder = Some(ShortcutRecorder::new(action_id, slot));
        self.recorder_focus.focus(window, cx);
        cx.notify();
    }

    pub(crate) fn cancel_recording_shortcut(&mut self, cx: &mut Context<Self>) {
        if self.recorder.take().is_some() {
            cx.notify();
        }
    }

    /// Invoked from `cx.intercept_keystrokes` before GPUI action/chord dispatch
    /// so already-bound global shortcuts and chord prefixes are captured cleanly.
    pub(crate) fn handle_recorder_keystroke(
        &mut self,
        ks: &Keystroke,
        cx: &mut Context<Self>,
    ) {
        let Some(rec) = self.recorder.as_mut() else {
            return;
        };
        let no_mods = !ks.modifiers.control
            && !ks.modifiers.alt
            && !ks.modifiers.shift
            && !ks.modifiers.platform;

        if no_mods && ks.key.eq_ignore_ascii_case("escape") {
            self.recorder = None;
            cx.notify();
            return;
        }
        if no_mods && ks.key.eq_ignore_ascii_case("backspace") {
            rec.strokes.clear();
            rec.error = None;
            rec.conflicts.clear();
            cx.notify();
            return;
        }

        let Some(stroke) = keystroke_to_stroke(ks) else {
            // Modifier-only press: ignore.
            return;
        };

        if rec.strokes.len() >= 2 || rec.error.is_some() {
            rec.strokes.clear();
        }
        rec.strokes.push(stroke);

        let action_id = rec.action_id;
        let slot = rec.slot;
        let strokes = rec.strokes.clone();
        match validate_sequence(&strokes) {
            Ok(normalized) => {
                let conflicts = find_conflicts(&self.settings, action_id, slot, &normalized);
                if let Some(rec) = self.recorder.as_mut() {
                    rec.error = None;
                    rec.conflicts = conflicts;
                }
            }
            Err(msg) => {
                if let Some(rec) = self.recorder.as_mut() {
                    rec.error = Some(msg.to_string());
                    rec.conflicts.clear();
                }
            }
        }
        cx.notify();
    }

    fn commit_recorded_shortcut(&mut self, replace_conflict: bool, cx: &mut Context<Self>) {
        let Some(rec) = self.recorder.clone() else {
            return;
        };
        let normalized = match validate_sequence(&rec.strokes) {
            Ok(n) => n,
            Err(msg) => {
                if let Some(active) = self.recorder.as_mut() {
                    active.error = Some(msg.to_string());
                }
                cx.notify();
                return;
            }
        };

        let conflicts = find_conflicts(&self.settings, rec.action_id, rec.slot, &normalized);
        let mut target_slot = rec.slot;
        if !conflicts.is_empty() {
            if !replace_conflict {
                if let Some(active) = self.recorder.as_mut() {
                    active.conflicts = conflicts;
                }
                cx.notify();
                return;
            }
            for conflict in conflicts {
                if conflict.action_id == rec.action_id
                    && let Some(slot_idx) = target_slot
                {
                    let current = active_bindings(&self.settings, rec.action_id);
                    if let Some(removed_idx) =
                        current.iter().position(|b| b == &conflict.binding)
                        && removed_idx < slot_idx
                    {
                        target_slot = Some(slot_idx - 1);
                    }
                }
                remove_binding(&mut self.settings, conflict.action_id, &conflict.binding);
            }
        }

        set_binding(&mut self.settings, rec.action_id, target_slot, Some(normalized));
        self.recorder = None;
        self.apply_shortcuts(cx);
        self.save_settings(cx);
        cx.notify();
    }

    fn unbind_recorded_shortcut(&mut self, cx: &mut Context<Self>) {
        let Some(rec) = self.recorder.take() else {
            return;
        };
        if let Some(slot) = rec.slot {
            set_binding(&mut self.settings, rec.action_id, Some(slot), None);
            self.apply_shortcuts(cx);
            self.save_settings(cx);
        }
        cx.notify();
    }

    fn render_card(
        &self,
        title: &'static str,
        subtitle: Option<&'static str>,
        rows: Vec<AnyElement>,
        cx: &App,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (fg, muted, border, header_bg, card_bg) = (
            theme.foreground,
            theme.muted_foreground,
            theme.border,
            theme.sidebar,
            theme.background,
        );

        let mut card = v_flex()
            .w_full()
            .max_w(px(860.))
            .rounded(px(8.))
            .border_1()
            .border_color(border)
            .bg(card_bg)
            .overflow_hidden()
            .child(
                h_flex()
                    .w_full()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .items_center()
                    .bg(header_bg)
                    .border_b_1()
                    .border_color(border)
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(fg)
                            .child(title),
                    )
                    .children(subtitle.map(|sub| {
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(muted)
                            .child(format!("· {sub}"))
                    })),
            );

        let total = rows.len();
        for (idx, row) in rows.into_iter().enumerate() {
            let is_last = idx + 1 == total;
            card = card.child(
                div()
                    .w_full()
                    .when(!is_last, |el| el.border_b_1().border_color(border))
                    .child(row),
            );
        }

        h_flex().w_full().justify_center().px_4().child(card)
    }

    fn render_setting_row(
        &self,
        title: &'static str,
        description: impl Into<SharedString>,
        control: AnyElement,
        cx: &App,
    ) -> AnyElement {
        let theme = cx.theme();
        let (fg, muted) = (theme.foreground, theme.muted_foreground);
        h_flex()
            .w_full()
            .px_3()
            .py_3()
            .gap_4()
            .items_center()
            .justify_between()
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(2.))
                    .child(div().text_sm().text_color(fg).child(title))
                    .child(div().text_xs().text_color(muted).child(description.into())),
            )
            .child(h_flex().flex_shrink_0().items_center().gap_2().child(control))
            .into_any_element()
    }

    fn render_toggle_button(
        &self,
        id: &'static str,
        checked: bool,
        on_toggle: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let label = if checked { "On" } else { "Off" };
        let button = Button::new(id)
            .small()
            .w(px(64.))
            .label(label)
            .on_click(cx.listener(move |this, _, window, cx| on_toggle(this, window, cx)));
        if checked {
            button.primary().into_any_element()
        } else {
            button.outline().into_any_element()
        }
    }

    fn render_general_tab(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let saved_dir = self
            .settings
            .general
            .notes_dir
            .clone()
            .unwrap_or_else(default_notes_dir);
        let is_default_dir = self.settings.general.notes_dir.is_none();
        let mut dir_desc = saved_dir.display().to_string();
        if let Some(cli_dir) = &self.notes_arg {
            dir_desc.push_str(&format!(
                "  (overridden this session by CLI: {})",
                cli_dir.display()
            ));
        }

        let folder_controls = h_flex()
            .gap_2()
            .child(
                Button::new("choose-notes-folder")
                    .small()
                    .outline()
                    .label("Choose folder…")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.choose_notes_folder(window, cx)
                    })),
            )
            .when(!is_default_dir, |el| {
                el.child(
                    Button::new("reset-notes-folder")
                        .small()
                        .ghost()
                        .label("Reset")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.switch_notes_folder(None, window, cx)
                        })),
                )
            })
            .into_any_element();

        let startup_updates_ctrl = self.render_toggle_button(
            "toggle-startup-updates",
            self.settings.general.check_updates_on_startup,
            |this, _, cx| {
                this.settings.general.check_updates_on_startup =
                    !this.settings.general.check_updates_on_startup;
                this.save_settings(cx);
                cx.notify();
            },
            cx,
        );

        let restore_panels_ctrl = self.render_toggle_button(
            "toggle-restore-panels",
            self.settings.general.restore_panel_state,
            |this, _, cx| {
                this.settings.general.restore_panel_state =
                    !this.settings.general.restore_panel_state;
                if this.settings.general.restore_panel_state {
                    this.settings.general.show_sidebar = this.show_sidebar;
                    this.settings.general.show_list = this.show_list;
                }
                this.save_settings(cx);
                cx.notify();
            },
            cx,
        );

        let config_desc = self
            .settings_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "Not persisted (APPDATA unavailable)".to_string());

        let synced_desc = self.settings.synced_folder.as_ref().map_or_else(
            || "Disconnected".to_string(),
            |path| {
                let status = if self.synced_folder_available() { "" } else { " (unavailable)" };
                format!("{}{status}", path.display())
            },
        );
        let synced_controls = h_flex().gap_2()
            .child(Button::new("choose-synced-folder").small().outline().label("Choose folder…")
                .on_click(cx.listener(|this, _, window, cx| this.choose_synced_folder(window, cx))))
            .when(self.settings.synced_folder.is_some(), |el| {
                el.child(Button::new("disconnect-synced-folder").small().ghost().label("Disconnect")
                    .on_click(cx.listener(|this, _, window, cx| this.set_synced_folder(None, window, cx))))
            })
            .into_any_element();
        let storage_rows = vec![
            self.render_setting_row("Notes folder", dir_desc, folder_controls, cx),
            self.render_setting_row("Synced Folder", synced_desc, synced_controls, cx),
            self.render_setting_row(
                "Settings file",
                config_desc,
                div().into_any_element(),
                cx,
            ),
        ];

        let drive_connecting = matches!(self.drive_sync_status, DriveSyncStatus::Connecting);
        let drive_syncing = matches!(self.drive_sync_status, DriveSyncStatus::Syncing);
        let drive_disconnecting = self.drive_disconnecting;
        let (drive_conn_desc, drive_conn_ctrl): (String, AnyElement) =
            if self.settings.google_drive.enabled || drive_disconnecting {
                let email = self
                    .settings
                    .google_drive
                    .account_email
                    .as_deref()
                    .unwrap_or("Google account");
                let status_label = if drive_disconnecting {
                    "Disconnecting…"
                } else {
                    match &self.drive_sync_status {
                        DriveSyncStatus::Idle => {
                            if self.drive_mount_available() {
                                "Connected"
                            } else {
                                "Local mirror unavailable"
                            }
                        }
                        DriveSyncStatus::Connecting => "Connecting…",
                        DriveSyncStatus::Syncing => "Syncing…",
                        DriveSyncStatus::Synced(summary) => summary.as_str(),
                        DriveSyncStatus::Error(err) => err.as_str(),
                    }
                };
                let desc = format!("Connected as {email} · {status_label}");
                let ctrl = h_flex()
                    .gap_2()
                    .child(
                        Button::new("drive-sync-now")
                            .small()
                            .outline()
                            .disabled(
                                drive_syncing || self.drive_disconnect_confirm || drive_disconnecting,
                            )
                            .label(if drive_syncing { "Syncing…" } else { "Sync now" })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.trigger_drive_sync(window, cx)
                            })),
                    )
                    .child(
                        Button::new("drive-disconnect")
                            .small()
                            .ghost()
                            .disabled(self.drive_disconnect_confirm || drive_disconnecting)
                            .label(if drive_disconnecting {
                                "Disconnecting…"
                            } else {
                                "Disconnect"
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.request_disconnect_google_drive(cx)
                            })),
                    )
                    .into_any_element();
                (desc, ctrl)
            } else {
                let desc = match &self.drive_sync_status {
                    DriveSyncStatus::Connecting => {
                        "Connecting… Complete sign-in in your browser.".to_string()
                    }
                    DriveSyncStatus::Error(err) => format!("Not connected · {err}"),
                    _ if self.drive_pending_client.is_some() => {
                        "Not connected · credentials.json imported".to_string()
                    }
                    _ => "Not connected".to_string(),
                };
                let connect_btn = Button::new("drive-connect")
                    .small()
                    .disabled(drive_connecting)
                    .label(if drive_connecting { "Connecting…" } else { "Connect" })
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.connect_google_drive(window, cx)
                    }));
                let connect_btn = if self.drive_pending_client.is_some() {
                    connect_btn.primary()
                } else {
                    connect_btn.outline()
                };
                let ctrl = h_flex()
                    .gap_2()
                    .child(
                        Button::new("drive-import-creds")
                            .small()
                            .outline()
                            .disabled(drive_connecting)
                            .label("Import credentials.json…")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.import_drive_credentials(window, cx)
                            })),
                    )
                    .child(connect_btn)
                    .into_any_element();
                (desc, ctrl)
            };

        let drive_folder_row = if self.settings.google_drive.enabled || drive_disconnecting {
            self.render_setting_row(
                "Drive folder name",
                format!(
                    "{} (disconnect to change)",
                    self.settings.google_drive.folder_name
                ),
                div().into_any_element(),
                cx,
            )
        } else {
            self.render_setting_row(
                "Drive folder name",
                "Top-level folder in Google Drive and sidebar mount name.",
                div()
                    .w(px(220.))
                    .child(Input::new(&self.drive_folder_input).small())
                    .into_any_element(),
                cx,
            )
        };

        let mirror_is_default = self.settings.google_drive.mirror_dir.is_none();
        let mirror_desc = match self.settings.google_drive.effective_mirror_dir() {
            Some(path) if mirror_is_default => format!("{} (default)", path.display()),
            Some(path) => path.display().to_string(),
            None => "Unavailable (APPDATA unavailable)".to_string(),
        };
        let mirror_controls = h_flex()
            .gap_2()
            .child(
                Button::new("drive-choose-mirror")
                    .small()
                    .outline()
                    .disabled(drive_connecting || drive_syncing || drive_disconnecting)
                    .label("Choose folder…")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.choose_drive_mirror_dir(window, cx)
                    })),
            )
            .when(!mirror_is_default, |el| {
                el.child(
                    Button::new("drive-reset-mirror")
                        .small()
                        .ghost()
                        .disabled(drive_connecting || drive_syncing || drive_disconnecting)
                        .label("Reset")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.reset_drive_mirror_dir(window, cx)
                        })),
                )
            })
            .into_any_element();

        let mut drive_rows = vec![
            self.render_setting_row("Connection", drive_conn_desc, drive_conn_ctrl, cx),
        ];
        if self.drive_disconnect_confirm {
            let theme = cx.theme();
            drive_rows.push(
                h_flex()
                    .w_full()
                    .px_3()
                    .py_2()
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .bg(theme.sidebar)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(theme.foreground)
                            .child(if drive_disconnecting {
                                "Disconnecting Google Drive…"
                            } else {
                                "Disconnect Google Drive? Choose whether to keep or delete the local mirror files."
                            }),
                    )
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .gap_2()
                            .items_center()
                            .child(
                                Button::new("drive-disconnect-keep")
                                    .small()
                                    .outline()
                                    .disabled(drive_disconnecting)
                                    .label("Keep local files")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.confirm_disconnect_google_drive(false, window, cx)
                                    })),
                            )
                            .child(
                                Button::new("drive-disconnect-delete")
                                    .small()
                                    .danger()
                                    .disabled(drive_disconnecting)
                                    .label("Delete local mirror")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.confirm_disconnect_google_drive(true, window, cx)
                                    })),
                            )
                            .child(
                                Button::new("drive-disconnect-cancel")
                                    .small()
                                    .ghost()
                                    .disabled(drive_disconnecting)
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.cancel_disconnect_google_drive(cx)
                                    })),
                            ),
                    )
                    .into_any_element(),
            );
        }
        drive_rows.push(drive_folder_row);
        drive_rows.push(self.render_setting_row(
            "Local mirror folder",
            mirror_desc,
            mirror_controls,
            cx,
        ));

        let (updates_desc, updates_ctrl): (String, AnyElement) = match &self.update_state {
            UpdateState::Idle => (
                format!("v{CURRENT_VERSION}"),
                Button::new("settings-check-updates")
                    .small()
                    .outline()
                    .label("Check for updates")
                    .on_click(cx.listener(|this, _, _, cx| this.check_for_updates(true, cx)))
                    .into_any_element(),
            ),
            UpdateState::Checking => (
                format!("v{CURRENT_VERSION} · Checking for updates…"),
                Button::new("settings-check-updates")
                    .small()
                    .outline()
                    .disabled(true)
                    .label("Checking…")
                    .into_any_element(),
            ),
            UpdateState::UpToDate => (
                format!("v{CURRENT_VERSION} · Up to date"),
                Button::new("settings-check-updates")
                    .small()
                    .outline()
                    .label("Check for updates")
                    .on_click(cx.listener(|this, _, _, cx| this.check_for_updates(true, cx)))
                    .into_any_element(),
            ),
            UpdateState::Available(info) => {
                let info_for_click = info.clone();
                let label = format!("Update to v{}", info.version);
                (
                    format!("v{CURRENT_VERSION} · v{} available", info.version),
                    Button::new("settings-install-update")
                        .small()
                        .primary()
                        .label(label)
                        .tooltip("Download, verify SHA-256, and restart with the new version")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.install_update(info_for_click.clone(), cx)
                        }))
                        .into_any_element(),
                )
            }
            UpdateState::Installing(new_version) => (
                format!("v{CURRENT_VERSION} · Updating to v{new_version}…"),
                Button::new("settings-install-update")
                    .small()
                    .outline()
                    .disabled(true)
                    .label("Updating…")
                    .into_any_element(),
            ),
            UpdateState::Error(err) => (
                format!("v{CURRENT_VERSION} · {err}"),
                Button::new("settings-retry-updates")
                    .small()
                    .outline()
                    .label("Retry")
                    .on_click(cx.listener(|this, _, _, cx| this.check_for_updates(true, cx)))
                    .into_any_element(),
            ),
        };

        let behavior_rows = vec![
            self.render_setting_row("Updates", updates_desc, updates_ctrl, cx),
            self.render_setting_row(
                "Check for updates on startup",
                "Look for newer GitHub Releases automatically when Notes launches.",
                startup_updates_ctrl,
                cx,
            ),
            self.render_setting_row(
                "Remember panel visibility",
                "Restore the folders sidebar and note list state on next launch.",
                restore_panels_ctrl,
                cx,
            ),
        ];

        let tray = self.settings.tray;
        let no_tray = self.desktop.no_tray;
        let tray_enabled_ctrl = Button::new("toggle-tray-enabled")
            .small()
            .outline()
            .selected(effective_tray(tray, no_tray))
            .disabled(no_tray)
            .label(if effective_tray(tray, no_tray) {
                "On"
            } else {
                "Off"
            })
            .on_click(cx.listener(|this, _, _, cx| {
                this.settings.tray.tray_enabled = !this.settings.tray.tray_enabled;
                this.save_settings(cx);
                cx.notify();
            }))
            .into_any_element();

        let close_action_ctrl = h_flex()
            .gap_1()
            .children(CloseAction::ALL.into_iter().enumerate().map(|(idx, action)| {
                Button::new(("tray-close-action", idx))
                    .small()
                    .outline()
                    .selected(tray.close_action == action)
                    .label(action.label())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.settings.tray.close_action = action;
                        this.save_settings(cx);
                        cx.notify();
                    }))
            }))
            .into_any_element();

        let minimize_action_ctrl = h_flex()
            .gap_1()
            .children(
                MinimizeAction::ALL
                    .into_iter()
                    .enumerate()
                    .map(|(idx, action)| {
                        Button::new(("tray-minimize-action", idx))
                            .small()
                            .outline()
                            .selected(tray.minimize_action == action)
                            .label(action.label())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.settings.tray.minimize_action = action;
                                this.save_settings(cx);
                                cx.notify();
                            }))
                    }),
            )
            .into_any_element();

        let tray_click_ctrl = h_flex()
            .gap_1()
            .children(TrayClick::ALL.into_iter().enumerate().map(|(idx, click)| {
                Button::new(("tray-click-action", idx))
                    .small()
                    .outline()
                    .selected(tray.tray_click == click)
                    .label(click.label())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.settings.tray.tray_click = click;
                        this.save_settings(cx);
                        cx.notify();
                    }))
            }))
            .into_any_element();

        let relaunch_ctrl = h_flex()
            .gap_1()
            .children(
                RelaunchAction::ALL
                    .into_iter()
                    .enumerate()
                    .map(|(idx, action)| {
                        Button::new(("tray-relaunch-action", idx))
                            .small()
                            .outline()
                            .selected(tray.relaunch_action == action)
                            .label(action.label())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.settings.tray.relaunch_action = action;
                                this.save_settings(cx);
                                cx.notify();
                            }))
                    }),
            )
            .into_any_element();

        let startup_enabled = is_startup_enabled();
        let startup_ctrl = self.render_toggle_button(
            "toggle-start-with-windows",
            startup_enabled,
            |this, _, cx| {
                this.set_startup_enabled(!is_startup_enabled(), cx);
            },
            cx,
        );

        let tray_rows = vec![
            self.render_setting_row(
                "System tray & background mode",
                if no_tray {
                    "Disabled for this session by --no-tray."
                } else {
                    "Keep Notes running in the notification area for instant shortcut access."
                },
                tray_enabled_ctrl,
                cx,
            ),
            self.render_setting_row(
                "Close button (X)",
                "Choose whether closing the window hides Notes to the tray or quits.",
                close_action_ctrl,
                cx,
            ),
            self.render_setting_row(
                "Minimize button (_)",
                "Choose whether minimizing hides Notes to the tray or stays on the taskbar.",
                minimize_action_ctrl,
                cx,
            ),
            self.render_setting_row(
                "Tray icon click",
                "Action when clicking the Notes icon in the notification area.",
                tray_click_ctrl,
                cx,
            ),
            self.render_setting_row(
                "Shortcut (Ctrl+Alt+N) when focused",
                "Action when re-launching Notes while its window is already focused.",
                relaunch_ctrl,
                cx,
            ),
            self.render_setting_row(
                "Start minimized with Windows",
                "Launch Notes minimized in the background when you sign in.",
                startup_ctrl,
                cx,
            ),
        ];

        vec![
            self.render_card("Storage", None, storage_rows, cx)
                .into_any_element(),
            self.render_card(
                "Google Drive (BYOK)",
                Some("Optional · Bring your own Google Cloud Desktop OAuth credentials (drive.file scope — syncs app-created notes only)."),
                drive_rows,
                cx,
            )
            .into_any_element(),
            self.render_card("Behavior", None, behavior_rows, cx)
                .into_any_element(),
            self.render_card("System Tray & Background", None, tray_rows, cx)
                .into_any_element(),
        ]
    }

    fn render_appearance_tab(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let current = self.settings.appearance.theme;
        let theme_controls = h_flex()
            .gap_1()
            .children(ThemePreference::ALL.into_iter().enumerate().map(|(idx, pref)| {
                let selected = current == pref;
                let btn = Button::new(("theme-pref", idx))
                    .small()
                    .label(pref.label())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.settings.appearance.theme = pref;
                        this.apply_theme(window, cx);
                        this.save_settings(cx);
                        cx.notify();
                    }));
                if selected {
                    btn.primary().into_any_element()
                } else {
                    btn.outline().into_any_element()
                }
            }))
            .into_any_element();

        let rows = vec![self.render_setting_row(
            "Theme",
            "Follow Windows appearance or force Light or Dark mode.",
            theme_controls,
            cx,
        )];

        vec![
            self.render_card("Appearance", None, rows, cx)
                .into_any_element(),
        ]
    }

    fn render_editor_tab(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let wrap_ctrl = self.render_toggle_button(
            "toggle-soft-wrap",
            self.settings.editor.soft_wrap,
            |this, window, cx| {
                this.settings.editor.soft_wrap = !this.settings.editor.soft_wrap;
                this.apply_editor_settings(window, cx);
                this.save_settings(cx);
                cx.notify();
            },
            cx,
        );

        let lines_ctrl = self.render_toggle_button(
            "toggle-line-numbers",
            self.settings.editor.line_numbers,
            |this, window, cx| {
                this.settings.editor.line_numbers = !this.settings.editor.line_numbers;
                this.apply_editor_settings(window, cx);
                this.save_settings(cx);
                cx.notify();
            },
            cx,
        );

        let font_size = self.settings.editor.font_size;
        let font_ctrl = h_flex()
            .gap_2()
            .items_center()
            .child(
                Button::new("font-size-dec")
                    .small()
                    .outline()
                    .label("−")
                    .disabled(font_size <= MIN_FONT_SIZE)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.settings.editor.font_size =
                            this.settings.editor.font_size.saturating_sub(1).max(MIN_FONT_SIZE);
                        this.save_settings(cx);
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .w(px(48.))
                    .text_center()
                    .text_sm()
                    .child(format!("{font_size} px")),
            )
            .child(
                Button::new("font-size-inc")
                    .small()
                    .outline()
                    .label("+")
                    .disabled(font_size >= MAX_FONT_SIZE)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.settings.editor.font_size =
                            (this.settings.editor.font_size + 1).min(MAX_FONT_SIZE);
                        this.save_settings(cx);
                        cx.notify();
                    })),
            )
            .into_any_element();

        let current_delay = self.settings.editor.autosave_delay_ms;
        let delay_ctrl = h_flex()
            .gap_1()
            .children(AUTOSAVE_PRESETS_MS.iter().copied().map(|ms| {
                let label = if ms >= 1000 {
                    format!("{}s", ms / 1000)
                } else {
                    format!("{ms}ms")
                };
                let selected = current_delay == ms;
                let btn = Button::new(("autosave", ms as usize))
                    .small()
                    .label(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.settings.editor.autosave_delay_ms = ms;
                        this.save_settings(cx);
                        cx.notify();
                    }));
                if selected {
                    btn.primary().into_any_element()
                } else {
                    btn.outline().into_any_element()
                }
            }))
            .into_any_element();

        let rows = vec![
            self.render_setting_row(
                "Soft wrap",
                "Wrap long lines to fit the editor width.",
                wrap_ctrl,
                cx,
            ),
            self.render_setting_row(
                "Line numbers",
                "Show line numbers in the editor gutter.",
                lines_ctrl,
                cx,
            ),
            self.render_setting_row(
                "Font size",
                "Editor text size in pixels (10–28 px).",
                font_ctrl,
                cx,
            ),
            self.render_setting_row(
                "Autosave delay",
                "How long to wait after typing before saving the note to disk.",
                delay_ctrl,
                cx,
            ),
        ];

        vec![
            self.render_card("Editor", None, rows, cx)
                .into_any_element(),
        ]
    }

    fn render_recorder_bar(&self, rec: &ShortcutRecorder, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (fg, muted, border, bg) = (
            theme.foreground,
            theme.muted_foreground,
            theme.border,
            theme.sidebar,
        );

        let preview = rec
            .preview_binding()
            .map(|b| format_binding(&b))
            .unwrap_or_else(|| "Press shortcut…".to_string());
        let hint = match rec.strokes.len() {
            0 => "Press keys (Esc to cancel)",
            1 => "Press a 2nd key for a chord, or Save",
            _ => "Chord captured — click Save",
        };
        let can_save = !rec.strokes.is_empty() && rec.error.is_none();
        let has_conflict = !rec.conflicts.is_empty();

        v_flex()
            .w_full()
            .px_3()
            .py_2()
            .gap_2()
            .bg(bg)
            .border_t_1()
            .border_color(border)
            .key_context("ShortcutRecorder")
            .track_focus(&self.recorder_focus)
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .px_2()
                                    .py(px(3.))
                                    .rounded(px(5.))
                                    .border_1()
                                    .border_color(fg)
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(fg)
                                    .child(preview),
                            )
                            .child(div().text_xs().text_color(muted).child(hint)),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .when(can_save && !has_conflict, |el| {
                                el.child(
                                    Button::new("rec-save")
                                        .xsmall()
                                        .primary()
                                        .label("Save")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.commit_recorded_shortcut(false, cx)
                                        })),
                                )
                            })
                            .when(rec.slot.is_some(), |el| {
                                el.child(
                                    Button::new("rec-unbind")
                                        .xsmall()
                                        .ghost()
                                        .label("Unbind")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.unbind_recorded_shortcut(cx)
                                        })),
                                )
                            })
                            .child(
                                Button::new("rec-cancel")
                                    .xsmall()
                                    .ghost()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.cancel_recording_shortcut(cx)
                                    })),
                            ),
                    ),
            )
            .children(rec.error.as_ref().map(|err| {
                div()
                    .text_xs()
                    .text_color(fg)
                    .child(err.clone())
            }))
            .when(!rec.conflicts.is_empty(), |el| {
                let message = if rec.conflicts.len() == 1 {
                    let conflict = &rec.conflicts[0];
                    if conflict.is_prefix_collision {
                        format!(
                            "Conflicts with chord \"{}\" on {}.",
                            format_binding(&conflict.binding),
                            conflict.action_label
                        )
                    } else {
                        format!("Already assigned to {}.", conflict.action_label)
                    }
                } else {
                    let details: Vec<String> = rec
                        .conflicts
                        .iter()
                        .map(|c| format!("{} ({})", c.action_label, format_binding(&c.binding)))
                        .collect();
                    format!("Conflicts with {}.", details.join(", "))
                };
                el.child(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .items_center()
                        .justify_between()
                        .child(div().text_xs().text_color(fg).child(message))
                        .child(
                            Button::new("rec-replace")
                                .xsmall()
                                .primary()
                                .label("Replace")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.commit_recorded_shortcut(true, cx)
                                })),
                        ),
                )
            })
            .into_any_element()
    }

    fn render_shortcuts_tab(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = cx.theme();
        let (fg, muted, border, header_bg) = (
            theme.foreground,
            theme.muted_foreground,
            theme.border,
            theme.sidebar,
        );

        let query = self.shortcut_filter.read(cx).value().trim().to_lowercase();
        let has_overrides = SHORTCUTS.iter().any(|s| is_customized(&self.settings, s.id));

        let mut sections: Vec<AnyElement> = Vec::new();

        // Filter bar + Reset all
        sections.push(
            h_flex()
                .w_full()
                .justify_center()
                .px_4()
                .child(
                    h_flex()
                        .w_full()
                        .max_w(px(860.))
                        .gap_2()
                        .items_center()
                        .child(
                            div().flex_1().child(
                                Input::new(&self.shortcut_filter)
                                    .prefix(Icon::new(IconName::Search).small().text_color(muted))
                                    .cleanable(true),
                            ),
                        )
                        .child(
                            Button::new("reset-all-shortcuts")
                                .small()
                                .outline()
                                .label("Reset all")
                                .disabled(!has_overrides)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.recorder = None;
                                    reset_all_shortcuts(&mut this.settings);
                                    this.apply_shortcuts(cx);
                                    this.save_settings(cx);
                                    cx.notify();
                                })),
                        ),
                )
                .into_any_element(),
        );

        for category in ShortcutCategory::ALL {
            let mut rows: Vec<AnyElement> = Vec::new();
            for spec in SHORTCUTS.iter().filter(|s| s.category == category) {
                let bindings = active_bindings(&self.settings, spec.id);
                if !query.is_empty() {
                    let label_hit = spec.label.to_lowercase().contains(&query);
                    let key_hit = bindings
                        .iter()
                        .any(|b| format_binding(b).to_lowercase().contains(&query) || b.contains(&query));
                    if !label_hit && !key_hit {
                        continue;
                    }
                }

                let customized = is_customized(&self.settings, spec.id);
                let action_id = spec.id;
                let recording_this = self
                    .recorder
                    .as_ref()
                    .filter(|r| r.action_id == action_id);

                let mut pills = h_flex().gap_1().items_center();
                if bindings.is_empty() {
                    pills = pills.child(
                        Button::new(SharedString::from(format!("bind-empty-{action_id}")))
                            .xsmall()
                            .ghost()
                            .label("Not set")
                            .tooltip("Click to assign a shortcut")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.start_recording_shortcut(action_id, None, window, cx)
                            })),
                    );
                } else {
                    for (slot, binding) in bindings.iter().enumerate() {
                        let formatted = format_binding(binding);
                        pills = pills.child(
                            Button::new((action_id, slot))
                                .xsmall()
                                .outline()
                                .label(formatted)
                                .tooltip("Click to change or unbind")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.start_recording_shortcut(action_id, Some(slot), window, cx)
                                })),
                        );
                    }
                    if bindings.len() < MAX_BINDINGS_PER_ACTION {
                        pills = pills.child(
                            Button::new(SharedString::from(format!("add-binding-{action_id}")))
                                .xsmall()
                                .ghost()
                                .label("+")
                                .tooltip("Add alternate shortcut")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.start_recording_shortcut(action_id, None, window, cx)
                                })),
                        );
                    }
                }

                if customized {
                    pills = pills.child(
                        Button::new(SharedString::from(format!("reset-shortcut-{action_id}")))
                            .xsmall()
                            .ghost()
                            .label("Reset")
                            .tooltip("Reset to default shortcut")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if this.recorder.as_ref().is_some_and(|r| r.action_id == action_id) {
                                    this.recorder = None;
                                }
                                reset_shortcut(&mut this.settings, action_id);
                                this.apply_shortcuts(cx);
                                this.save_settings(cx);
                                cx.notify();
                            })),
                    );
                }

                let row = v_flex()
                    .w_full()
                    .child(
                        h_flex()
                            .w_full()
                            .px_3()
                            .py_2()
                            .min_h(px(40.))
                            .gap_3()
                            .items_center()
                            .justify_between()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .min_w_0()
                                    .child(div().text_sm().text_color(fg).truncate().child(spec.label))
                                    .when(spec.context.is_some(), |el| {
                                        el.child(
                                            div()
                                                .px(px(6.))
                                                .py(px(1.))
                                                .rounded(px(4.))
                                                .bg(header_bg)
                                                .border_1()
                                                .border_color(border)
                                                .text_xs()
                                                .text_color(muted)
                                                .child("Editor"),
                                        )
                                    }),
                            )
                            .child(pills),
                    )
                    .children(recording_this.map(|rec| self.render_recorder_bar(rec, cx)))
                    .into_any_element();
                rows.push(row);
            }

            if !rows.is_empty() {
                sections.push(
                    self.render_card(category.label(), None, rows, cx)
                        .into_any_element(),
                );
            }
        }

        // Built-in (read-only) reference card
        let builtin_rows: Vec<AnyElement> = BUILTIN_SHORTCUTS
            .iter()
            .filter(|b| {
                query.is_empty()
                    || b.label.to_lowercase().contains(&query)
                    || b.keys.to_lowercase().contains(&query)
                    || b.scope.to_lowercase().contains(&query)
            })
            .map(|b| {
                h_flex()
                    .w_full()
                    .px_3()
                    .py_2()
                    .min_h(px(36.))
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(div().text_sm().text_color(muted).child(b.label))
                            .child(
                                div()
                                    .px(px(6.))
                                    .py(px(1.))
                                    .rounded(px(4.))
                                    .bg(header_bg)
                                    .border_1()
                                    .border_color(border)
                                    .text_xs()
                                    .text_color(muted)
                                    .child(b.scope),
                            ),
                    )
                    .child(
                        div()
                            .px_2()
                            .py(px(2.))
                            .rounded(px(4.))
                            .border_1()
                            .border_color(border)
                            .text_xs()
                            .text_color(muted)
                            .child(b.keys),
                    )
                    .into_any_element()
            })
            .collect();

        if !builtin_rows.is_empty() {
            sections.push(
                self.render_card("Built-in", Some("read-only"), builtin_rows, cx)
                    .into_any_element(),
            );
        }

        if sections.len() == 1 {
            sections.push(
                h_flex()
                    .w_full()
                    .justify_center()
                    .px_4()
                    .child(
                        div()
                            .w_full()
                            .max_w(px(860.))
                            .py_3()
                            .text_sm()
                            .text_color(muted)
                            .child("No shortcuts match that filter."),
                    )
                    .into_any_element(),
            );
        }

        sections
    }

    pub(crate) fn render_settings(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let border = cx.theme().border;
        let sidebar_tooltip = self.tooltip("Folders panel", "toggle_sidebar");

        let sections = match self.settings_tab {
            SettingsTab::General => self.render_general_tab(cx),
            SettingsTab::Appearance => self.render_appearance_tab(cx),
            SettingsTab::Editor => self.render_editor_tab(cx),
            SettingsTab::Shortcuts => self.render_shortcuts_tab(cx),
        };

        v_flex()
            .id("settings-pane")
            .flex_1()
            .min_w_0()
            .h_full()
            .child(
                h_flex()
                    .p_2()
                    .gap_2()
                    .border_b_1()
                    .border_color(border)
                    .child(
                        Button::new("settings-toggle-sidebar")
                            .small()
                            .ghost()
                            .icon(IconName::PanelLeft)
                            .selected(self.show_sidebar)
                            .tooltip(sidebar_tooltip)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_sidebar = !this.show_sidebar;
                                this.persist_panel_state(cx);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("settings-back-to-notes")
                            .small()
                            .ghost()
                            .label("Back to Notes")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.close_settings(window, cx)
                            })),
                    )
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("Settings"))
                    .child(div().flex_1())
                    .children(SettingsTab::ALL.into_iter().enumerate().map(|(idx, tab)| {
                        let selected = self.settings_tab == tab;
                        Button::new(("settings-tab", idx))
                            .small()
                            .ghost()
                            .selected(selected)
                            .label(tab.label())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if this.settings_tab != tab {
                                    this.settings_tab = tab;
                                    this.recorder = None;
                                    cx.notify();
                                }
                            }))
                    })),
            )
            .children(self.render_status(cx))
            .child(
                v_flex()
                    .id("settings-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .py_4()
                    .gap_4()
                    .children(sections),
            )
    }
}
