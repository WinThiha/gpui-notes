//! Windows notification icon, instance messages, and main window controls.

use std::cell::Cell;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::future::poll_fn;
use std::io;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::task::{Poll, Waker};
use std::thread::{self, JoinHandle};

use crate::settings::{MinimizeAction, TrayClick, TraySettings, is_startup_enabled};
use crate::single::{TRAY_WINDOW_CLASS, WM_APP_ACTIVATE, WM_APP_QUIT};

#[derive(Clone, Copy)]
pub enum TrayCommand {
    Activate,
    ToggleFromTray,
    ShowFromTray,
    NewNote,
    OpenSettings,
    ToggleStartup,
    MinimizeToTray,
    Quit,
}

/// A single foreground consumer, woken by either Win32 callback thread.
#[derive(Default)]
pub struct TrayCommands {
    pending: Mutex<PendingCommands>,
}

#[derive(Default)]
struct PendingCommands {
    queue: VecDeque<TrayCommand>,
    waker: Option<Waker>,
}

impl TrayCommands {
    fn send(&self, command: TrayCommand) {
        let waker = {
            let mut pending = self.pending.lock().unwrap_or_else(|err| err.into_inner());
            pending.queue.push_back(command);
            pending.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    pub async fn recv(&self) -> TrayCommand {
        poll_fn(|cx| {
            let mut pending = self.pending.lock().unwrap_or_else(|err| err.into_inner());
            if let Some(command) = pending.queue.pop_front() {
                Poll::Ready(command)
            } else {
                pending.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        })
        .await
    }
}

#[derive(Clone, Copy)]
struct TrayPreferences {
    settings: TraySettings,
    icon_visible: bool,
}

#[derive(Clone)]
struct TrayIdentity {
    instance_key: String,
    tooltip: [u16; 128],
}

struct Shared {
    preferences: Mutex<TrayPreferences>,
    identity: Mutex<TrayIdentity>,
    main_hwnd: AtomicIsize,
    commands: Arc<TrayCommands>,
}

impl Shared {
    fn preferences(&self) -> TrayPreferences {
        *self
            .preferences
            .lock()
            .unwrap_or_else(|err| err.into_inner())
    }

    fn identity(&self) -> TrayIdentity {
        self.identity
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }
}

pub struct TrayHandle {
    hwnd: isize,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl TrayHandle {
    pub fn set_settings(&self, settings: TraySettings) {
        self.shared
            .preferences
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .settings = settings;
    }

    pub fn set_icon_visible(&self, visible: bool) {
        let changed = {
            let mut preferences = self
                .shared
                .preferences
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            std::mem::replace(&mut preferences.icon_visible, visible) != visible
        };
        if changed {
            // SAFETY: this message carries no pointers and is handled by the tray thread.
            unsafe { PostMessageW(self.hwnd as Handle, WM_UPDATE_ICON, 0, 0) };
        }
    }

    pub fn set_main_hwnd(&self, hwnd: isize) {
        self.shared.main_hwnd.store(hwnd, Ordering::Relaxed);
    }

    pub fn set_identity(&self, instance_key: String, folder_name: Option<&str>) {
        let tooltip = format_tooltip(folder_name);
        *self
            .shared
            .identity
            .lock()
            .unwrap_or_else(|err| err.into_inner()) = TrayIdentity {
            instance_key,
            tooltip,
        };
        // SAFETY: this message carries no pointers and is handled by the tray thread.
        unsafe { PostMessageW(self.hwnd as Handle, WM_UPDATE_IDENTITY, 0, 0) };
    }

    /// Must be called on the thread that owns the GPUI window.
    pub fn subclass_main_window(&self, hwnd: isize) -> io::Result<()> {
        const SUBCLASS_ID: usize = 1;
        let shared = Arc::into_raw(self.shared.clone());
        // SAFETY: the callback owns the Arc reference until WM_NCDESTROY.
        if unsafe { SetWindowSubclass(hwnd as Handle, main_subclass, SUBCLASS_ID, shared as usize) }
            == 0
        {
            // SAFETY: installation failed, so the callback cannot free this reference.
            unsafe { drop(Arc::from_raw(shared)) };
            return Err(io::Error::other("could not subclass the Notes window"));
        }
        Ok(())
    }

    pub fn shutdown(&mut self) {
        if let Some(thread) = self.thread.take() {
            // SAFETY: the message has no borrowed data and the tray thread owns the window.
            unsafe { PostMessageW(self.hwnd as Handle, WM_CLOSE, 0, 0) };
            let _ = thread.join();
        }
    }
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub fn start(
    instance_key: String,
    folder_name: Option<&str>,
    settings: TraySettings,
    icon_visible: bool,
) -> io::Result<(TrayHandle, Arc<TrayCommands>)> {
    let tooltip = format_tooltip(folder_name);
    let commands = Arc::new(TrayCommands::default());
    let shared = Arc::new(Shared {
        preferences: Mutex::new(TrayPreferences {
            settings,
            icon_visible,
        }),
        identity: Mutex::new(TrayIdentity {
            instance_key: instance_key.clone(),
            tooltip,
        }),
        main_hwnd: AtomicIsize::new(0),
        commands: commands.clone(),
    });
    let (ready, result) = mpsc::sync_channel(1);
    let thread = {
        let shared = shared.clone();
        thread::Builder::new()
            .name("notes-tray".into())
            .spawn(move || run(instance_key, shared, ready))?
    };
    match result
        .recv()
        .map_err(io::Error::other)
        .and_then(|result| result)
    {
        Ok(hwnd) => Ok((
            TrayHandle {
                hwnd,
                shared,
                thread: Some(thread),
            },
            commands,
        )),
        Err(err) => {
            let _ = thread.join();
            Err(err)
        }
    }
}

fn format_tooltip(folder_name: Option<&str>) -> [u16; 128] {
    let label = folder_name.map_or_else(|| "Notes".into(), |name| format!("Notes - {name}"));
    let mut tooltip = [0; 128];
    let mut end = 0;
    for ch in label.chars() {
        let len = ch.len_utf16();
        if end + len >= tooltip.len() {
            break;
        }
        ch.encode_utf16(&mut tooltip[end..end + len]);
        end += len;
    }
    tooltip
}

struct TrayWindow {
    shared: Arc<Shared>,
    taskbar_created: u32,
    icon: Handle,
    icon_added: Cell<bool>,
    menu_open: Cell<bool>,
    closing: Cell<bool>,
    skip_click: Cell<bool>,
}

impl TrayWindow {
    fn update_icon(&self, hwnd: Handle, visible: bool) {
        if visible == self.icon_added.get() {
            return;
        }
        let tooltip = self.shared.identity().tooltip;
        let mut data = NotifyIconData {
            size: size_of::<NotifyIconData>() as u32,
            hwnd,
            id: 1,
            flags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            callback_message: WM_TRAY_ICON,
            icon: self.icon,
            tip: tooltip,
            state: 0,
            state_mask: 0,
            info: [0; 256],
            version: 0,
            info_title: [0; 64],
            info_flags: 0,
            guid: [0; 4],
            balloon_icon: null_mut(),
        };
        // SAFETY: data has the NOTIFYICONDATAW layout and both handles are owned
        // by the tray thread. Windows copies the icon information during the call.
        let added = unsafe {
            let success = Shell_NotifyIconW(if visible { NIM_ADD } else { NIM_DELETE }, &mut data);
            if visible && success != 0 {
                // Receive keyboard context-menu events with the mouse message layout.
                data.version = NOTIFYICON_VERSION;
                Shell_NotifyIconW(NIM_SETVERSION, &mut data);
            }
            visible && success != 0
        };
        self.icon_added.set(added);
        self.skip_click.set(false);
    }

    fn update_identity(&self, hwnd: Handle) {
        let identity = self.shared.identity();
        let title = wide(&identity.instance_key);
        // SAFETY: title is NUL-terminated and hwnd is owned by the tray thread.
        unsafe { SetWindowTextW(hwnd, title.as_ptr()) };
        if self.icon_added.get() {
            let mut data = NotifyIconData {
                size: size_of::<NotifyIconData>() as u32,
                hwnd,
                id: 1,
                flags: NIF_TIP,
                callback_message: 0,
                icon: null_mut(),
                tip: identity.tooltip,
                state: 0,
                state_mask: 0,
                info: [0; 256],
                version: 0,
                info_title: [0; 64],
                info_flags: 0,
                guid: [0; 4],
                balloon_icon: null_mut(),
            };
            // SAFETY: data has the NOTIFYICONDATAW layout and hwnd is owned by the tray thread.
            unsafe { Shell_NotifyIconW(NIM_MODIFY, &mut data) };
        }
    }

    fn icon_message(&self, hwnd: Handle, message: u32) {
        let preferences = self.shared.preferences();
        if !preferences.icon_visible || !self.icon_added.get() {
            return;
        }
        let click = preferences.settings.tray_click;
        let command = match message {
            WM_LBUTTONUP if !self.skip_click.replace(false) => match click {
                TrayClick::Toggle => Some(TrayCommand::ToggleFromTray),
                TrayClick::Show => Some(TrayCommand::ShowFromTray),
                TrayClick::DoubleClick => None,
            },
            WM_LBUTTONDBLCLK => {
                // The shell sends a second button-up after a double-click.
                self.skip_click.set(true);
                (click == TrayClick::DoubleClick).then_some(TrayCommand::ShowFromTray)
            }
            WM_RBUTTONUP | WM_CONTEXTMENU if !self.menu_open.replace(true) => {
                let command = self.popup_menu(hwnd);
                self.menu_open.set(false);
                if self.closing.get() {
                    // SAFETY: the menu has finished and this is the owner thread.
                    unsafe { DestroyWindow(hwnd) };
                    return;
                }
                command
            }
            _ => None,
        };
        if let Some(command) = command {
            self.shared.commands.send(command);
        }
    }

    fn popup_menu(&self, hwnd: Handle) -> Option<TrayCommand> {
        let main = self.shared.main_hwnd.load(Ordering::Relaxed) as Handle;
        // SAFETY: menu handles are used on the owner thread. The label buffers
        // are NUL-terminated, and AppendMenuW copies them during the call.
        unsafe {
            let mut cursor = Point::default();
            if GetCursorPos(&mut cursor) == 0 {
                return None;
            }
            let menu = CreatePopupMenu();
            if menu.is_null() {
                return None;
            }
            let visible = window_visible(main);
            let show_hide = if visible { "Hide Notes" } else { "Show Notes" };
            AppendMenuW(menu, 0, 1, wide(show_hide).as_ptr());
            SetMenuDefaultItem(menu, 1, 0);
            AppendMenuW(menu, 0, 2, wide("New Note").as_ptr());
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
            AppendMenuW(menu, 0, 3, wide("Settings...").as_ptr());
            let startup = if is_startup_enabled() { MF_CHECKED } else { 0 };
            AppendMenuW(menu, startup, 4, wide("Start with Windows").as_ptr());
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
            AppendMenuW(menu, 0, 5, wide("Quit").as_ptr());

            SetForegroundWindow(hwnd);
            let selected = TrackPopupMenuEx(
                menu,
                TPM_RIGHTBUTTON | TPM_RETURNCMD,
                cursor.x,
                cursor.y,
                hwnd,
                null(),
            );
            PostMessageW(hwnd, WM_NULL, 0, 0);
            DestroyMenu(menu);
            match selected {
                1 if visible => Some(TrayCommand::MinimizeToTray),
                1 => Some(TrayCommand::ShowFromTray),
                2 => Some(TrayCommand::NewNote),
                3 => Some(TrayCommand::OpenSettings),
                4 => Some(TrayCommand::ToggleStartup),
                5 => Some(TrayCommand::Quit),
                _ => None,
            }
        }
    }
}

impl Drop for TrayWindow {
    fn drop(&mut self) {
        // SAFETY: LoadImageW without LR_SHARED supplies an owned icon.
        unsafe { DestroyIcon(self.icon) };
    }
}

fn run(
    instance_key: String,
    shared: Arc<Shared>,
    ready: mpsc::SyncSender<io::Result<isize>>,
) {
    let class_name = wide(TRAY_WINDOW_CLASS);
    let title = wide(&instance_key);
    // SAFETY: all Win32 structures are properly initialized. The state pointer
    // stays valid until the HWND is destroyed on this thread.
    unsafe {
        let module = GetModuleHandleW(null());
        let taskbar_created = RegisterWindowMessageW(wide("TaskbarCreated").as_ptr());
        let icon = LoadImageW(
            module,
            std::ptr::without_provenance(1), // MAKEINTRESOURCEW(1)
            IMAGE_ICON,
            GetSystemMetrics(SM_CXSMICON),
            GetSystemMetrics(SM_CYSMICON),
            LR_DEFAULTCOLOR,
        );
        if icon.is_null() {
            let _ = ready.send(Err(io::Error::last_os_error()));
            return;
        }
        let state = TrayWindow {
            shared,
            taskbar_created,
            icon,
            icon_added: Cell::new(false),
            menu_open: Cell::new(false),
            closing: Cell::new(false),
            skip_click: Cell::new(false),
        };
        let class = WindowClass {
            style: 0,
            wndproc: tray_wndproc,
            class_extra: 0,
            window_extra: 0,
            instance: module,
            icon: null_mut(),
            cursor: null_mut(),
            background: null_mut(),
            menu_name: null(),
            class_name: class_name.as_ptr(),
        };
        if RegisterClassW(&class) == 0 {
            let _ = ready.send(Err(io::Error::last_os_error()));
            return;
        }
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            module,
            null(),
        );
        if hwnd.is_null() {
            let _ = ready.send(Err(io::Error::last_os_error()));
        } else {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, (&raw const state) as isize);
            state.update_icon(hwnd, state.shared.preferences().icon_visible);
            if ready.send(Ok(hwnd as isize)).is_ok() {
                let mut message = Message::default();
                while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
                    TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
            if !state.closing.get() {
                DestroyWindow(hwnd);
            }
        }
        UnregisterClassW(class_name.as_ptr(), module);
    }
}

unsafe extern "system" fn tray_wndproc(
    hwnd: Handle,
    message: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    // SAFETY: run keeps the state alive through destruction of this window.
    // Cells allow window-procedure reentry while the native menu is open.
    unsafe {
        let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const TrayWindow;
        let Some(state) = state.as_ref() else {
            return DefWindowProcW(hwnd, message, wparam, lparam);
        };
        match message {
            WM_QUERYENDSESSION => return 1,
            WM_ENDSESSION if wparam != 0 => {
                state.update_icon(hwnd, false);
                state.shared.commands.send(TrayCommand::Quit);
            }
            WM_APP_ACTIVATE => state.shared.commands.send(TrayCommand::Activate),
            WM_APP_QUIT => state.shared.commands.send(TrayCommand::Quit),
            WM_TRAY_ICON => state.icon_message(hwnd, lparam as u32),
            WM_UPDATE_ICON => state.update_icon(hwnd, state.shared.preferences().icon_visible),
            WM_UPDATE_IDENTITY => state.update_identity(hwnd),
            WM_CLOSE => {
                state.closing.set(true);
                if state.menu_open.get() {
                    // Leave window destruction to the menu handler after it unwinds.
                    EndMenu();
                } else {
                    DestroyWindow(hwnd);
                }
            }
            WM_DESTROY => {
                state.closing.set(true);
                state.update_icon(hwnd, false);
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                PostQuitMessage(0);
            }
            registered if registered == state.taskbar_created && registered != WM_NULL => {
                state.icon_added.set(false);
                state.update_icon(hwnd, state.shared.preferences().icon_visible);
            }
            _ => return DefWindowProcW(hwnd, message, wparam, lparam),
        }
    }
    0
}

unsafe extern "system" fn main_subclass(
    hwnd: Handle,
    message: u32,
    wparam: usize,
    lparam: isize,
    id: usize,
    data: usize,
) -> isize {
    // SAFETY: subclass_main_window passed an Arc reference, which this
    // callback releases once after removing itself on WM_NCDESTROY.
    unsafe {
        let shared = data as *const Shared;
        if message == WM_NCDESTROY {
            RemoveWindowSubclass(hwnd, main_subclass, id);
            drop(Arc::from_raw(shared));
        } else if message == WM_SYSCOMMAND && wparam & 0xfff0 == SC_MINIMIZE {
            let preferences = (*shared).preferences();
            if preferences.icon_visible
                && preferences.settings.minimize_action == MinimizeAction::Tray
            {
                (*shared).commands.send(TrayCommand::MinimizeToTray);
                return 0;
            }
        }
        DefSubclassProc(hwnd, message, wparam, lparam)
    }
}

pub struct WindowController {
    hwnd: isize,
    was_maximized: AtomicBool,
}

impl WindowController {
    pub fn new(hwnd: isize) -> Self {
        Self {
            hwnd,
            was_maximized: AtomicBool::new(true),
        }
    }

    pub fn is_visible(&self) -> bool {
        window_visible(self.hwnd as Handle)
    }

    pub fn is_focused(&self) -> bool {
        // SAFETY: this just compares window handles.
        unsafe { GetForegroundWindow() == self.hwnd as Handle }
    }

    pub fn has_modal_popup(&self) -> bool {
        let hwnd = self.hwnd as Handle;
        // SAFETY: this just compares window handles.
        unsafe { GetLastActivePopup(hwnd) != hwnd }
    }

    pub fn hide(&self) {
        let hwnd = self.hwnd as Handle;
        // SAFETY: callers run on the thread that owns this window.
        unsafe {
            if self.is_visible() {
                self.was_maximized
                    .store(IsZoomed(hwnd) != 0, Ordering::Relaxed);
            }
            ShowWindow(hwnd, SW_HIDE);
        }
    }

    pub fn show(&self) {
        let hwnd = self.hwnd as Handle;
        // SAFETY: callers run on the thread that owns this window.
        unsafe {
            if IsIconic(hwnd) != 0 {
                ShowWindow(hwnd, SW_RESTORE);
            } else if IsWindowVisible(hwnd) == 0 {
                let action = if self.was_maximized.load(Ordering::Relaxed) {
                    SW_SHOWMAXIMIZED
                } else {
                    SW_SHOW
                };
                ShowWindow(hwnd, action);
            }
            BringWindowToTop(hwnd);
            SetForegroundWindow(hwnd);
        }
    }

    pub fn show_minimized_on_taskbar(&self) {
        // SAFETY: the GPUI thread owns the window and sets its initial visibility.
        unsafe { ShowWindow(self.hwnd as Handle, SW_SHOWMINNOACTIVE) };
    }
}

fn window_visible(hwnd: Handle) -> bool {
    // SAFETY: user32 validates both queries, including a null window handle.
    unsafe { IsWindowVisible(hwnd) != 0 && IsIconic(hwnd) == 0 }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

type Handle = *mut c_void;
type WndProc = unsafe extern "system" fn(Handle, u32, usize, isize) -> isize;
type SubclassProc = unsafe extern "system" fn(Handle, u32, usize, isize, usize, usize) -> isize;

const WM_NULL: u32 = 0;
const WM_DESTROY: u32 = 0x0002;
const WM_CLOSE: u32 = 0x0010;
const WM_QUERYENDSESSION: u32 = 0x0011;
const WM_ENDSESSION: u32 = 0x0016;
const WM_CONTEXTMENU: u32 = 0x007b;
const WM_NCDESTROY: u32 = 0x0082;
const WM_SYSCOMMAND: u32 = 0x0112;
const WM_LBUTTONUP: u32 = 0x0202;
const WM_LBUTTONDBLCLK: u32 = 0x0203;
const WM_RBUTTONUP: u32 = 0x0205;
const WM_TRAY_ICON: u32 = 0x8000 + 12;
const WM_UPDATE_ICON: u32 = 0x8000 + 13;
const WM_UPDATE_IDENTITY: u32 = 0x8000 + 14;
const SC_MINIMIZE: usize = 0xf020;

const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
const WS_POPUP: u32 = 0x8000_0000;
const GWLP_USERDATA: i32 = -21;
const IMAGE_ICON: u32 = 1;
const LR_DEFAULTCOLOR: u32 = 0;
const SM_CXSMICON: i32 = 49;
const SM_CYSMICON: i32 = 50;
const NIM_ADD: u32 = 0;
const NIM_MODIFY: u32 = 1;
const NIM_DELETE: u32 = 2;
const NIM_SETVERSION: u32 = 4;
const NOTIFYICON_VERSION: u32 = 3;
const NIF_MESSAGE: u32 = 1;
const NIF_ICON: u32 = 2;
const NIF_TIP: u32 = 4;
const MF_CHECKED: u32 = 8;
const MF_SEPARATOR: u32 = 0x0800;
const TPM_RIGHTBUTTON: u32 = 2;
const TPM_RETURNCMD: u32 = 0x0100;
const SW_HIDE: i32 = 0;
const SW_SHOWMAXIMIZED: i32 = 3;
const SW_SHOW: i32 = 5;
const SW_SHOWMINNOACTIVE: i32 = 7;
const SW_RESTORE: i32 = 9;

#[repr(C)]
#[derive(Default)]
struct Point {
    x: i32,
    y: i32,
}

#[repr(C)]
#[derive(Default)]
struct Message {
    hwnd: Handle,
    message: u32,
    wparam: usize,
    lparam: isize,
    time: u32,
    point: Point,
    private: u32,
}

#[repr(C)]
struct WindowClass {
    style: u32,
    wndproc: WndProc,
    class_extra: i32,
    window_extra: i32,
    instance: Handle,
    icon: Handle,
    cursor: Handle,
    background: Handle,
    menu_name: *const u16,
    class_name: *const u16,
}

#[repr(C)]
struct NotifyIconData {
    size: u32,
    hwnd: Handle,
    id: u32,
    flags: u32,
    callback_message: u32,
    icon: Handle,
    tip: [u16; 128],
    state: u32,
    state_mask: u32,
    info: [u16; 256],
    version: u32,
    info_title: [u16; 64],
    info_flags: u32,
    guid: [u32; 4],
    balloon_icon: Handle,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleW(name: *const u16) -> Handle;
}

#[link(name = "shell32")]
unsafe extern "system" {
    fn Shell_NotifyIconW(message: u32, data: *mut NotifyIconData) -> i32;
}

#[link(name = "comctl32")]
unsafe extern "system" {
    fn SetWindowSubclass(hwnd: Handle, callback: SubclassProc, id: usize, data: usize) -> i32;
    fn RemoveWindowSubclass(hwnd: Handle, callback: SubclassProc, id: usize) -> i32;
    fn DefSubclassProc(hwnd: Handle, message: u32, wparam: usize, lparam: isize) -> isize;
}

#[link(name = "user32")]
unsafe extern "system" {
    fn RegisterClassW(class: *const WindowClass) -> u16;
    fn UnregisterClassW(class: *const u16, instance: Handle) -> i32;
    fn CreateWindowExW(
        ex_style: u32,
        class: *const u16,
        title: *const u16,
        style: u32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        parent: Handle,
        menu: Handle,
        instance: Handle,
        param: *const c_void,
    ) -> Handle;
    fn DestroyWindow(hwnd: Handle) -> i32;
    fn SetWindowTextW(hwnd: Handle, text: *const u16) -> i32;
    fn DefWindowProcW(hwnd: Handle, message: u32, wparam: usize, lparam: isize) -> isize;
    #[cfg_attr(target_pointer_width = "32", link_name = "GetWindowLongW")]
    fn GetWindowLongPtrW(hwnd: Handle, index: i32) -> isize;
    #[cfg_attr(target_pointer_width = "32", link_name = "SetWindowLongW")]
    fn SetWindowLongPtrW(hwnd: Handle, index: i32, value: isize) -> isize;
    fn RegisterWindowMessageW(name: *const u16) -> u32;
    fn GetMessageW(message: *mut Message, hwnd: Handle, min: u32, max: u32) -> i32;
    fn TranslateMessage(message: *const Message) -> i32;
    fn DispatchMessageW(message: *const Message) -> isize;
    fn PostMessageW(hwnd: Handle, message: u32, wparam: usize, lparam: isize) -> i32;
    fn PostQuitMessage(code: i32);
    fn LoadImageW(
        instance: Handle,
        name: *const u16,
        kind: u32,
        width: i32,
        height: i32,
        flags: u32,
    ) -> Handle;
    fn DestroyIcon(icon: Handle) -> i32;
    fn GetSystemMetrics(index: i32) -> i32;
    fn IsWindowVisible(hwnd: Handle) -> i32;
    fn IsIconic(hwnd: Handle) -> i32;
    fn IsZoomed(hwnd: Handle) -> i32;
    fn GetLastActivePopup(hwnd: Handle) -> Handle;
    fn GetForegroundWindow() -> Handle;
    fn ShowWindow(hwnd: Handle, command: i32) -> i32;
    fn BringWindowToTop(hwnd: Handle) -> i32;
    fn SetForegroundWindow(hwnd: Handle) -> i32;
    fn GetCursorPos(point: *mut Point) -> i32;
    fn CreatePopupMenu() -> Handle;
    fn AppendMenuW(menu: Handle, flags: u32, id: usize, label: *const u16) -> i32;
    fn SetMenuDefaultItem(menu: Handle, id: u32, by_position: u32) -> i32;
    fn TrackPopupMenuEx(
        menu: Handle,
        flags: u32,
        x: i32,
        y: i32,
        hwnd: Handle,
        params: *const c_void,
    ) -> i32;
    fn EndMenu() -> i32;
    fn DestroyMenu(menu: Handle) -> i32;
}

#[cfg(test)]
mod tests {
    use super::format_tooltip;

    fn text(buffer: &[u16; 128]) -> String {
        let end = buffer.iter().position(|&unit| unit == 0).unwrap();
        String::from_utf16(&buffer[..end]).unwrap()
    }

    #[test]
    fn tooltip_names_default_and_custom_folders() {
        assert_eq!(text(&format_tooltip(None)), "Notes");
        assert_eq!(text(&format_tooltip(Some("Personal"))), "Notes - Personal");
    }

    #[test]
    fn tooltip_truncates_long_ascii_at_127_units() {
        let long = "a".repeat(256);
        let tooltip = format_tooltip(Some(&long));
        assert_eq!(text(&tooltip), format!("Notes - {}", &long[..119]));
        assert_eq!(tooltip[127], 0);
    }

    #[test]
    fn tooltip_does_not_split_a_surrogate_pair() {
        let emoji = "📝".repeat(64);
        let tooltip = format_tooltip(Some(&emoji));
        let label = text(&tooltip);
        assert_eq!(label, format!("Notes - {}", "📝".repeat(59)));
        assert_eq!(label.encode_utf16().count(), 126);
        assert_eq!(tooltip[126..], [0, 0]);
    }
}
