//! Coordinate launches and shutdowns for each notes folder.

use std::ffi::c_void;
use std::path::Path;
use std::time::{Duration, Instant};

type Handle = *mut c_void;
type Window = *mut c_void;

pub const TRAY_WINDOW_CLASS: &str = "GpuiNotes::Tray";
pub const WM_APP_ACTIVATE: u32 = 0x8000 + 10;
pub const WM_APP_QUIT: u32 = 0x8000 + 11;

const WINDOW_CLASS: &str = "Zed::Window";
const WM_CLOSE: u32 = 0x0010;
const SW_SHOW: i32 = 5;
const SW_RESTORE: i32 = 9;
const ERROR_ALREADY_EXISTS: u32 = 183;
const SYNCHRONIZE: u32 = 0x0010_0000;
const ACTIVATION_TIMEOUT: Duration = Duration::from_secs(2);
const ACTIVATION_RETRY: Duration = Duration::from_millis(25);
const QUIT_TIMEOUT: Duration = Duration::from_secs(3);

#[link(name = "user32")]
unsafe extern "system" {
    fn FindWindowW(class: *const u16, title: *const u16) -> Window;
    fn EnumWindows(callback: unsafe extern "system" fn(Window, isize) -> i32, param: isize) -> i32;
    fn GetClassNameW(hwnd: Window, class: *mut u16, capacity: i32) -> i32;
    fn GetWindowThreadProcessId(hwnd: Window, pid: *mut u32) -> u32;
    fn AllowSetForegroundWindow(pid: u32) -> i32;
    fn PostMessageW(hwnd: Window, message: u32, wparam: usize, lparam: isize) -> i32;
    fn IsIconic(hwnd: Window) -> i32;
    fn IsWindowVisible(hwnd: Window) -> i32;
    fn ShowWindow(hwnd: Window, command: i32) -> i32;
    fn SetForegroundWindow(hwnd: Window) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateMutexW(security: *const c_void, initial_owner: i32, name: *const u16) -> Handle;
    fn GetLastError() -> u32;
    fn CloseHandle(handle: Handle) -> i32;
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
    fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
}

pub fn instance_key(root: &Path) -> String {
    let path = std::fs::canonicalize(root)
        .or_else(|_| std::path::absolute(root))
        .unwrap_or_else(|_| root.to_path_buf());
    let path = path.to_string_lossy();
    let mut key = if let Some(unc) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else {
        path.strip_prefix(r"\\?\").unwrap_or(&path).to_owned()
    };
    if cfg!(windows) {
        key = key.replace('/', "\\").to_lowercase();
    }
    let trimmed = key.trim_end_matches('\\');
    if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' && trimmed.len() < key.len() {
        key.truncate(3);
    } else {
        key.truncate(trimmed.len());
    }
    key
}

pub fn mutex_name(key: &str) -> String {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in key.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!(r"Local\GpuiNotes.{hash:016x}")
}

/// Keeps the named mutex alive for the lifetime of the application.
pub struct InstanceGuard(Handle);

// SAFETY: the mutex is opened without taking ownership. Its handle may be
// retained or closed on any thread.
unsafe impl Send for InstanceGuard {}

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the guard owns this handle and closes it once.
            unsafe { CloseHandle(self.0) };
        }
    }
}

pub enum AcquireResult {
    Acquired(InstanceGuard),
    Existing,
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

struct InstanceWindows {
    tray_class: Vec<u16>,
    key: Vec<u16>,
    window_class: Vec<u16>,
    title: Vec<u16>,
}

impl InstanceWindows {
    fn new(key: &str, title: &str) -> Self {
        Self {
            tray_class: wide(TRAY_WINDOW_CLASS),
            key: wide(key),
            window_class: wide(WINDOW_CLASS),
            title: wide(title),
        }
    }

    fn find(&self) -> Option<(Window, bool)> {
        // SAFETY: all names are NUL-terminated and live through these calls.
        unsafe {
            let tray = FindWindowW(self.tray_class.as_ptr(), self.key.as_ptr());
            if !tray.is_null() {
                return Some((tray, true));
            }
            let window = FindWindowW(self.window_class.as_ptr(), self.title.as_ptr());
            (!window.is_null()).then_some((window, false))
        }
    }
}

fn window_pid(window: Window) -> u32 {
    let mut pid = 0;
    // SAFETY: pid is writable and user32 validates the window handle.
    unsafe { GetWindowThreadProcessId(window, &mut pid) };
    pid
}

fn focus_window(window: Window) {
    // SAFETY: the window handle is only passed to user32, which validates it.
    unsafe {
        if IsIconic(window) != 0 {
            ShowWindow(window, SW_RESTORE);
        } else if IsWindowVisible(window) == 0 {
            ShowWindow(window, SW_SHOW);
        }
        SetForegroundWindow(window);
    }
}

/// Focus a legacy GPUI window by title.
pub fn focus_existing(title: &str) -> bool {
    let (class, title) = (wide(WINDOW_CLASS), wide(title));
    // SAFETY: both names are NUL-terminated and live through the call.
    let window = unsafe { FindWindowW(class.as_ptr(), title.as_ptr()) };
    if window.is_null() {
        return false;
    }
    focus_window(window);
    true
}

/// Try to acquire the single-instance mutex for `root` without activating any
/// existing window. Returns `None` when another Notes instance already owns it.
pub fn try_acquire(root: &Path) -> Option<InstanceGuard> {
    let key = instance_key(root);
    let name = wide(&mutex_name(&key));
    // SAFETY: the name is NUL-terminated and the returned handle, if any, is owned.
    let (handle, already_exists) = unsafe {
        let handle = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
        let already_exists = !handle.is_null() && GetLastError() == ERROR_ALREADY_EXISTS;
        (handle, already_exists)
    };
    let guard = InstanceGuard(handle);
    if already_exists {
        drop(guard);
        None
    } else {
        Some(guard)
    }
}

pub fn acquire_or_activate(root: &Path, title: &str, minimized: bool) -> AcquireResult {
    if let Some(guard) = try_acquire(root) {
        // The app can still launch if Windows fails to create the mutex.
        return AcquireResult::Acquired(guard);
    }
    if minimized {
        return AcquireResult::Existing;
    }

    let key = instance_key(root);
    let windows = InstanceWindows::new(&key, title);
    let deadline = Instant::now() + ACTIVATION_TIMEOUT;
    loop {
        if let Some((window, tray)) = windows.find() {
            if !tray {
                focus_window(window);
                break;
            }
            let pid = window_pid(window);
            // SAFETY: the window handle and PID came from user32.
            let posted = unsafe {
                if pid != 0 {
                    AllowSetForegroundWindow(pid);
                }
                PostMessageW(window, WM_APP_ACTIVATE, 0, 0)
            };
            if posted != 0 {
                break;
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        std::thread::sleep(ACTIVATION_RETRY.min(remaining));
    }
    AcquireResult::Existing
}

fn signal_quit(window: Window, message: u32) -> Option<Handle> {
    let pid = window_pid(window);
    // SAFETY: Win32 validates the PID and window handle. A non-null process
    // handle belongs to this call and is closed locally or handed to the waiter.
    unsafe {
        let process = if pid != 0 && pid != std::process::id() {
            OpenProcess(SYNCHRONIZE, 0, pid)
        } else {
            std::ptr::null_mut()
        };
        if PostMessageW(window, message, 0, 0) != 0 {
            Some(process)
        } else {
            if !process.is_null() {
                CloseHandle(process);
            }
            None
        }
    }
}

fn wait_for_exit(process: Handle, deadline: Instant) {
    if !process.is_null() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        // SAFETY: the handle was opened with SYNCHRONIZE and is owned by this call.
        unsafe {
            WaitForSingleObject(process, remaining.as_millis() as u32);
            CloseHandle(process);
        }
    }
}

pub fn quit_existing(root: &Path, title: &str) -> bool {
    let windows = InstanceWindows::new(&instance_key(root), title);
    let Some((window, tray)) = windows.find() else {
        return false;
    };
    if let Some(process) = signal_quit(window, if tray { WM_APP_QUIT } else { WM_CLOSE }) {
        wait_for_exit(process, Instant::now() + QUIT_TIMEOUT);
    }
    true
}

unsafe extern "system" fn collect_tray_windows(window: Window, param: isize) -> i32 {
    let mut class = [0u16; 64];
    // SAFETY: EnumWindows passes the original pointer to the live vector
    // synchronously, and GetClassNameW receives a writable buffer.
    unsafe {
        let length = GetClassNameW(window, class.as_mut_ptr(), class.len() as i32);
        if length > 0
            && class[..length as usize]
                .iter()
                .copied()
                .eq(TRAY_WINDOW_CLASS.encode_utf16())
        {
            (*(param as *mut Vec<Window>)).push(window);
        }
    }
    1
}

pub fn quit_all() -> usize {
    let mut windows: Vec<Window> = Vec::new();
    // SAFETY: EnumWindows invokes the callback synchronously while the vector is live.
    unsafe {
        EnumWindows(
            collect_tray_windows,
            (&mut windows as *mut Vec<Window>) as isize,
        )
    };
    let processes: Vec<_> = windows
        .into_iter()
        .filter_map(|window| signal_quit(window, WM_APP_QUIT))
        .collect();
    let signaled = processes.len();
    let deadline = Instant::now() + QUIT_TIMEOUT;
    for process in processes {
        wait_for_exit(process, deadline);
    }
    signaled
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_key_ignores_case() {
        assert_eq!(
            instance_key(Path::new(r"C:\GpuiNotes-Instance-Test\Notebook")),
            instance_key(Path::new(r"c:\gpuinotes-instance-test\notebook"))
        );
    }

    #[test]
    fn instance_key_trims_trailing_slashes_and_keeps_drive_root() {
        assert_eq!(
            instance_key(Path::new(r"C:\GpuiNotes-Instance-Test\Notebook\\")),
            instance_key(Path::new(r"C:\GpuiNotes-Instance-Test\Notebook"))
        );
        assert_eq!(instance_key(Path::new(r"C:\")), r"c:\");
    }

    #[test]
    fn instance_key_strips_extended_prefix() {
        assert_eq!(
            instance_key(Path::new(r"\\?\C:\GpuiNotes-Instance-Test\Notebook")),
            instance_key(Path::new(r"C:\GpuiNotes-Instance-Test\Notebook"))
        );
    }

    #[test]
    fn mutex_name_is_win32_safe_and_has_a_known_fnv1a_hash() {
        assert_eq!(mutex_name("hello"), r"Local\GpuiNotes.a430d84680aabd0b");
        let name = mutex_name(r"c:\folder with spaces\notes");
        let hash = name.strip_prefix(r"Local\GpuiNotes.").unwrap();
        assert_eq!(hash.len(), 16);
        assert!(hash.bytes().all(|byte| byte.is_ascii_hexdigit()));
    }
}
