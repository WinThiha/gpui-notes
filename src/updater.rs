//! In-app update check, download, SHA-256 verification, and Windows restart handoff.
//!
//! Installed copies (detected by Inno Setup's `unins*.exe` next to `notes.exe`)
//! download `Notes-Setup.exe` and run a silent upgrade. Portable copies download
//! `notes.exe`, swap the binary in place via NTFS rename, and relaunch with
//! `--wait-pid` so the new instance waits for the old window to close.

#[cfg(test)]
use std::ffi::OsStr;
use std::ffi::{OsString, c_void};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use semver::Version;
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

const LATEST_RELEASE_URL: &str =
    "https://api.github.com/repos/WinThiha/gpui-notes/releases/latest";
const RELEASE_DOWNLOAD_PREFIX: &str =
    "https://github.com/WinThiha/gpui-notes/releases/download/";
const GITHUB_API_HEADERS: &str =
    "Accept: application/vnd.github+json\r\nX-GitHub-Api-Version: 2022-11-28\r\n";

const CHECKSUMS_ASSET: &str = "SHA256SUMS.txt";
const SETUP_ASSET: &str = "Notes-Setup.exe";
const PORTABLE_ASSET: &str = "notes.exe";
const TEMP_UPDATE_DIR: &str = "gpui-notes-update";

const MAX_TEXT_BYTES: u64 = 512 * 1024;
const MAX_BINARY_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallKind {
    InnoSetup,
    Portable,
}

impl InstallKind {
    fn asset_name(self) -> &'static str {
        match self {
            Self::InnoSetup => SETUP_ASSET,
            Self::Portable => PORTABLE_ASSET,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateInfo {
    pub version: String,
    pub tag_name: String,
    pub asset_name: String,
    pub asset_url: String,
    pub checksums_url: String,
    pub install_kind: InstallKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckOutcome {
    UpToDate,
    Available(UpdateInfo),
}

#[derive(Clone, Debug)]
pub struct PreparedUpdate {
    pub staged_path: PathBuf,
    pub install_kind: InstallKind,
}

#[cfg(test)]
#[derive(Debug, Default, PartialEq, Eq)]
pub struct CliArgs {
    pub wait_pid: Option<u32>,
    pub notes_dir: Option<PathBuf>,
}

/// Parse command-line arguments, stripping the internal `--wait-pid <pid>` flag.
#[cfg(test)]
pub fn parse_cli_args<I, S>(args: I) -> CliArgs
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let mut parsed = CliArgs::default();
    let mut iter = args.into_iter().skip(1);
    while let Some(arg) = iter.next() {
        let arg = arg.into();
        if arg == OsStr::new("--wait-pid") {
            if let Some(pid_arg) = iter.next() {
                let pid_os = pid_arg.into();
                parsed.wait_pid = pid_os.to_str().and_then(|s| s.parse::<u32>().ok());
            }
            continue;
        }
        if parsed.notes_dir.is_none() {
            parsed.notes_dir = Some(PathBuf::from(arg));
        }
    }
    parsed
}

/// Wait up to 15 seconds for the previous Notes process to exit before opening
/// the new window (so `single::focus_existing` does not attach to the dying one).
pub fn wait_for_pid_exit(pid: u32) {
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const TIMEOUT_MS: u32 = 15_000;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn WaitForSingleObject(handle: *mut c_void, millis: u32) -> u32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    // SAFETY: `OpenProcess` returns NULL if the process already exited or cannot
    // be opened; a non-null handle is waited on and closed once.
    unsafe {
        let handle = OpenProcess(SYNCHRONIZE, 0, pid);
        if !handle.is_null() {
            WaitForSingleObject(handle, TIMEOUT_MS);
            CloseHandle(handle);
        }
    }
}

/// Best-effort cleanup of leftovers from a previous portable or installer update.
pub fn cleanup_after_update() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = fs::remove_file(old_exe_path(&exe));
        if let Some(dir) = exe.parent() {
            let _ = fs::remove_file(dir.join("notes.update.tmp"));
        }
    }
    let _ = fs::remove_dir_all(std::env::temp_dir().join(TEMP_UPDATE_DIR));
}

pub fn detect_install_kind(exe_path: &Path) -> InstallKind {
    let Some(dir) = exe_path.parent() else {
        return InstallKind::Portable;
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return InstallKind::Portable;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let lower = name.to_string_lossy().to_ascii_lowercase();
        if lower.starts_with("unins") && lower.ends_with(".exe") {
            return InstallKind::InnoSetup;
        }
    }
    InstallKind::Portable
}

/// Query GitHub Releases for a version newer than `CURRENT_VERSION`.
pub fn check_for_update() -> Result<CheckOutcome, String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("Could not locate current executable: {e}"))?;
    let install_kind = detect_install_kind(&exe);
    let body = http_get_string(LATEST_RELEASE_URL, Some(GITHUB_API_HEADERS), Timeouts::API)?;
    parse_release_json(&body, CURRENT_VERSION, install_kind)
}

/// Download `SHA256SUMS.txt` and the target release asset, verifying SHA-256.
pub fn download_and_prepare(info: &UpdateInfo) -> Result<PreparedUpdate, String> {
    let sums = http_get_string(&info.checksums_url, None, Timeouts::API)?;
    let expected = parse_checksum(&sums, &info.asset_name)
        .ok_or_else(|| format!("Checksum for {} not found in release", info.asset_name))?;

    let staged_path = match info.install_kind {
        InstallKind::InnoSetup => {
            let dir = std::env::temp_dir().join(TEMP_UPDATE_DIR);
            fs::create_dir_all(&dir)
                .map_err(|e| format!("Could not create temp update folder: {e}"))?;
            dir.join(format!("Notes-Setup-{}.exe", info.version))
        }
        InstallKind::Portable => {
            let exe = std::env::current_exe()
                .map_err(|e| format!("Could not locate current executable: {e}"))?;
            let dir = exe
                .parent()
                .ok_or_else(|| "Current executable has no parent directory".to_string())?;
            dir.join("notes.update.tmp")
        }
    };

    let actual = http_download_and_sha256(&info.asset_url, &staged_path)?;
    if !actual.eq_ignore_ascii_case(&expected) {
        let _ = fs::remove_file(&staged_path);
        return Err("Downloaded update failed SHA-256 verification".to_string());
    }

    Ok(PreparedUpdate {
        staged_path,
        install_kind: info.install_kind,
    })
}

/// Apply the verified update and spawn the relaunch or silent installer.
/// The caller must flush unsaved notes beforehand and exit immediately on `Ok(())`.
pub fn apply_and_relaunch(
    prepared: &PreparedUpdate,
    notes_dir: Option<&Path>,
) -> Result<(), String> {
    match prepared.install_kind {
        InstallKind::InnoSetup => {
            let mut cmd = Command::new(&prepared.staged_path);
            cmd.args([
                "/VERYSILENT",
                "/SUPPRESSMSGBOXES",
                "/NORESTART",
                "/CLOSEAPPLICATIONS",
                "/RELAUNCH=1",
            ]);
            if let Some(dir) = notes_dir {
                let mut param = OsString::from("/NOTESDIR=");
                param.push(dir.as_os_str());
                cmd.arg(param);
            }
            cmd.spawn()
                .map_err(|e| format!("Could not start installer: {e}"))?;
            Ok(())
        }
        InstallKind::Portable => {
            let current_exe = std::env::current_exe()
                .map_err(|e| format!("Could not locate current executable: {e}"))?;
            let old_exe = old_exe_path(&current_exe);
            let _ = fs::remove_file(&old_exe);

            fs::rename(&current_exe, &old_exe)
                .map_err(|e| format!("Could not move current executable aside: {e}"))?;
            if let Err(err) = fs::rename(&prepared.staged_path, &current_exe) {
                let _ = fs::rename(&old_exe, &current_exe);
                return Err(format!("Could not move updated executable into place: {err}"));
            }

            let mut cmd = Command::new(&current_exe);
            cmd.arg("--wait-pid").arg(std::process::id().to_string());
            if let Some(dir) = notes_dir {
                cmd.arg("--").arg(dir);
            }
            if let Err(err) = cmd.spawn() {
                let _ = fs::remove_file(&current_exe);
                let _ = fs::rename(&old_exe, &current_exe);
                return Err(format!("Could not relaunch updated executable: {err}"));
            }
            Ok(())
        }
    }
}

fn old_exe_path(exe: &Path) -> PathBuf {
    let mut name = exe.as_os_str().to_os_string();
    name.push(".old");
    PathBuf::from(name)
}

pub fn parse_release_json(
    body: &str,
    current_version: &str,
    install_kind: InstallKind,
) -> Result<CheckOutcome, String> {
    let root: Value =
        serde_json::from_str(body).map_err(|e| format!("Invalid release response: {e}"))?;

    if root.get("draft").and_then(Value::as_bool).unwrap_or(false)
        || root
            .get("prerelease")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    {
        return Ok(CheckOutcome::UpToDate);
    }

    let tag_name = root
        .get("tag_name")
        .and_then(Value::as_str)
        .ok_or_else(|| "Release response missing tag_name".to_string())?;
    let latest = parse_version(tag_name)?;
    let current = parse_version(current_version)?;
    if latest <= current {
        return Ok(CheckOutcome::UpToDate);
    }

    let Some(assets) = root.get("assets").and_then(Value::as_array) else {
        return Ok(CheckOutcome::UpToDate);
    };
    let asset_name = install_kind.asset_name();
    let Some(asset_url) = find_asset_url(assets, asset_name) else {
        // Release exists, but CI has not finished uploading Windows assets yet.
        return Ok(CheckOutcome::UpToDate);
    };
    let Some(checksums_url) = find_asset_url(assets, CHECKSUMS_ASSET) else {
        return Ok(CheckOutcome::UpToDate);
    };

    if !asset_url.starts_with(RELEASE_DOWNLOAD_PREFIX)
        || !checksums_url.starts_with(RELEASE_DOWNLOAD_PREFIX)
    {
        return Err("Release asset URL is outside the expected GitHub repository".to_string());
    }

    Ok(CheckOutcome::Available(UpdateInfo {
        version: latest.to_string(),
        tag_name: tag_name.to_string(),
        asset_name: asset_name.to_string(),
        asset_url: asset_url.to_string(),
        checksums_url: checksums_url.to_string(),
        install_kind,
    }))
}

fn parse_version(raw: &str) -> Result<Version, String> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    Version::parse(trimmed).map_err(|e| format!("Invalid version '{raw}': {e}"))
}

fn find_asset_url<'a>(assets: &'a [Value], expected_name: &str) -> Option<&'a str> {
    assets.iter().find_map(|asset| {
        let name = asset.get("name")?.as_str()?;
        if name.eq_ignore_ascii_case(expected_name) {
            asset.get("browser_download_url")?.as_str()
        } else {
            None
        }
    })
}

pub fn parse_checksum(sums: &str, filename: &str) -> Option<String> {
    for line in sums.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let hash = parts.next()?.trim();
        let rest = parts.next()?.trim();
        let candidate = rest
            .trim_start_matches('*')
            .trim_start_matches("./")
            .trim_start_matches(".\\");
        if hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
            && candidate.eq_ignore_ascii_case(filename)
        {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

// --- Native WinHTTP HTTPS client ---

#[derive(Clone, Copy)]
struct Timeouts {
    resolve_ms: i32,
    connect_ms: i32,
    send_ms: i32,
    receive_ms: i32,
}

impl Timeouts {
    const API: Self = Self {
        resolve_ms: 10_000,
        connect_ms: 10_000,
        send_ms: 15_000,
        receive_ms: 30_000,
    };
    const DOWNLOAD: Self = Self {
        resolve_ms: 10_000,
        connect_ms: 15_000,
        send_ms: 30_000,
        receive_ms: 120_000,
    };
}

fn parse_https_url(url: &str) -> Result<(&str, u16, &str), String> {
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| format!("Only HTTPS URLs are supported: {url}"))?;
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    if authority.is_empty() {
        return Err(format!("URL is missing host: {url}"));
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() => {
            let port = p
                .parse::<u16>()
                .map_err(|_| format!("Invalid port in URL: {url}"))?;
            (h, port)
        }
        _ => (authority, 443),
    };
    Ok((host, port, path))
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

struct WinHttpHandle(*mut c_void);

impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: handle was created by WinHTTP and is closed exactly once.
            unsafe {
                WinHttpCloseHandle(self.0);
            }
        }
    }
}

#[link(name = "winhttp")]
unsafe extern "system" {
    fn WinHttpOpen(
        agent: *const u16,
        access_type: u32,
        proxy: *const u16,
        proxy_bypass: *const u16,
        flags: u32,
    ) -> *mut c_void;
    fn WinHttpSetTimeouts(
        handle: *mut c_void,
        resolve: i32,
        connect: i32,
        send: i32,
        receive: i32,
    ) -> i32;
    fn WinHttpConnect(
        session: *mut c_void,
        server_name: *const u16,
        server_port: u16,
        reserved: u32,
    ) -> *mut c_void;
    fn WinHttpOpenRequest(
        connect: *mut c_void,
        verb: *const u16,
        object_name: *const u16,
        version: *const u16,
        referrer: *const u16,
        accept_types: *const *const u16,
        flags: u32,
    ) -> *mut c_void;
    fn WinHttpSendRequest(
        request: *mut c_void,
        headers: *const u16,
        headers_len: u32,
        optional: *mut c_void,
        optional_len: u32,
        total_len: u32,
        context: usize,
    ) -> i32;
    fn WinHttpReceiveResponse(request: *mut c_void, reserved: *mut c_void) -> i32;
    fn WinHttpQueryHeaders(
        request: *mut c_void,
        info_level: u32,
        name: *const u16,
        buffer: *mut c_void,
        buffer_len: *mut u32,
        index: *mut u32,
    ) -> i32;
    fn WinHttpReadData(
        request: *mut c_void,
        buffer: *mut c_void,
        bytes_to_read: u32,
        bytes_read: *mut u32,
    ) -> i32;
    fn WinHttpCloseHandle(handle: *mut c_void) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetLastError() -> u32;
}

fn last_win_err(step: &str) -> String {
    // SAFETY: GetLastError has no preconditions.
    let code = unsafe { GetLastError() };
    format!("{step} failed (Windows error {code})")
}

fn http_get_to_sink(
    url: &str,
    extra_headers: Option<&str>,
    timeouts: Timeouts,
    max_bytes: u64,
    mut on_chunk: impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<(), String> {
    const WINHTTP_ACCESS_TYPE_DEFAULT_PROXY: u32 = 0;
    const WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY: u32 = 4;
    const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
    const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
    const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;

    let (host, port, path) = parse_https_url(url)?;
    let agent = wide(&format!("gpui-notes/{CURRENT_VERSION}"));
    let host_w = wide(host);
    let verb_w = wide("GET");
    let path_w = wide(path);
    let headers_w = extra_headers.map(wide);

    // SAFETY: all wide strings are NUL-terminated and live for the duration of
    // each WinHTTP call; all handles are wrapped in RAII `WinHttpHandle`.
    unsafe {
        let mut session_raw = WinHttpOpen(
            agent.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            std::ptr::null(),
            std::ptr::null(),
            0,
        );
        if session_raw.is_null() {
            session_raw = WinHttpOpen(
                agent.as_ptr(),
                WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
                std::ptr::null(),
                std::ptr::null(),
                0,
            );
        }
        if session_raw.is_null() {
            return Err(last_win_err("WinHttpOpen"));
        }
        let session = WinHttpHandle(session_raw);

        WinHttpSetTimeouts(
            session.0,
            timeouts.resolve_ms,
            timeouts.connect_ms,
            timeouts.send_ms,
            timeouts.receive_ms,
        );

        let connect_raw = WinHttpConnect(session.0, host_w.as_ptr(), port, 0);
        if connect_raw.is_null() {
            return Err(last_win_err("WinHttpConnect"));
        }
        let connect = WinHttpHandle(connect_raw);

        let request_raw = WinHttpOpenRequest(
            connect.0,
            verb_w.as_ptr(),
            path_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        );
        if request_raw.is_null() {
            return Err(last_win_err("WinHttpOpenRequest"));
        }
        let request = WinHttpHandle(request_raw);

        let (hdr_ptr, hdr_len) = match &headers_w {
            Some(h) => (h.as_ptr(), (h.len() - 1) as u32),
            None => (std::ptr::null(), 0),
        };
        if WinHttpSendRequest(
            request.0,
            hdr_ptr,
            hdr_len,
            std::ptr::null_mut(),
            0,
            0,
            0,
        ) == 0
        {
            return Err(last_win_err("WinHttpSendRequest"));
        }
        if WinHttpReceiveResponse(request.0, std::ptr::null_mut()) == 0 {
            return Err(last_win_err("WinHttpReceiveResponse"));
        }

        let mut status: u32 = 0;
        let mut status_size = std::mem::size_of::<u32>() as u32;
        if WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            std::ptr::null(),
            (&mut status as *mut u32).cast::<c_void>(),
            &mut status_size,
            std::ptr::null_mut(),
        ) == 0
        {
            return Err(last_win_err("WinHttpQueryHeaders"));
        }
        if status != 200 {
            return Err(format!("Server returned HTTP {status}"));
        }

        let mut total: u64 = 0;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let mut read: u32 = 0;
            if WinHttpReadData(
                request.0,
                buf.as_mut_ptr().cast::<c_void>(),
                buf.len() as u32,
                &mut read,
            ) == 0
            {
                return Err(last_win_err("WinHttpReadData"));
            }
            if read == 0 {
                break;
            }
            total = total.saturating_add(u64::from(read));
            if total > max_bytes {
                return Err("Download exceeded maximum allowed size".to_string());
            }
            on_chunk(&buf[..read as usize])?;
        }
    }
    Ok(())
}

fn http_get_string(
    url: &str,
    extra_headers: Option<&str>,
    timeouts: Timeouts,
) -> Result<String, String> {
    let mut bytes = Vec::new();
    http_get_to_sink(url, extra_headers, timeouts, MAX_TEXT_BYTES, |chunk| {
        bytes.extend_from_slice(chunk);
        Ok(())
    })?;
    String::from_utf8(bytes).map_err(|e| format!("Response was not valid UTF-8: {e}"))
}

fn http_download_and_sha256(url: &str, dest: &Path) -> Result<String, String> {
    let mut file =
        File::create(dest).map_err(|e| format!("Could not create {}: {e}", dest.display()))?;
    let mut hasher = Sha256::new();
    let result = http_get_to_sink(url, None, Timeouts::DOWNLOAD, MAX_BINARY_BYTES, |chunk| {
        file.write_all(chunk)
            .map_err(|e| format!("Could not write downloaded file: {e}"))?;
        hasher.update(chunk);
        Ok(())
    });
    if let Err(err) = result {
        drop(file);
        let _ = fs::remove_file(dest);
        return Err(err);
    }
    file.flush()
        .map_err(|e| format!("Could not flush downloaded file: {e}"))?;
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok(hex)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_args_parses_wait_pid_and_notes_dir() {
        assert_eq!(
            parse_cli_args(["notes.exe"]),
            CliArgs {
                wait_pid: None,
                notes_dir: None,
            }
        );
        assert_eq!(
            parse_cli_args(["notes.exe", "--wait-pid", "4321", r"D:\My Notes"]),
            CliArgs {
                wait_pid: Some(4321),
                notes_dir: Some(PathBuf::from(r"D:\My Notes")),
            }
        );
        assert_eq!(
            parse_cli_args(["notes.exe", r"D:\My Notes", "--wait-pid", "99"]),
            CliArgs {
                wait_pid: Some(99),
                notes_dir: Some(PathBuf::from(r"D:\My Notes")),
            }
        );
    }

    #[test]
    fn https_url_parsing() {
        assert_eq!(
            parse_https_url("https://api.github.com/repos/WinThiha/gpui-notes/releases/latest")
                .unwrap(),
            (
                "api.github.com",
                443,
                "/repos/WinThiha/gpui-notes/releases/latest"
            )
        );
        assert_eq!(
            parse_https_url("https://example.com:8443/path?a=1").unwrap(),
            ("example.com", 8443, "/path?a=1")
        );
        assert!(parse_https_url("http://example.com/file").is_err());
        assert!(parse_https_url("https:///nohost").is_err());
    }

    #[test]
    fn checksum_parsing_handles_common_formats() {
        let hash_a = "a".repeat(64);
        let hash_b = "B".repeat(64);
        let sums = format!(
            "# comment\n{hash_a}  Notes-Setup.exe\n{hash_b} *./notes.exe\nshort  bad.exe\n"
        );
        assert_eq!(parse_checksum(&sums, "Notes-Setup.exe"), Some(hash_a));
        assert_eq!(parse_checksum(&sums, "notes.exe"), Some("b".repeat(64)));
        assert_eq!(parse_checksum(&sums, "bad.exe"), None);
        assert_eq!(parse_checksum(&sums, "missing.exe"), None);
    }

    #[test]
    fn release_json_selects_matching_asset_and_skips_incomplete() {
        let json = r#"{
            "tag_name": "v0.4.0",
            "draft": false,
            "prerelease": false,
            "assets": [
                {
                    "name": "Notes-Setup.exe",
                    "browser_download_url": "https://github.com/WinThiha/gpui-notes/releases/download/v0.4.0/Notes-Setup.exe"
                },
                {
                    "name": "notes.exe",
                    "browser_download_url": "https://github.com/WinThiha/gpui-notes/releases/download/v0.4.0/notes.exe"
                },
                {
                    "name": "SHA256SUMS.txt",
                    "browser_download_url": "https://github.com/WinThiha/gpui-notes/releases/download/v0.4.0/SHA256SUMS.txt"
                }
            ]
        }"#;

        let installed = parse_release_json(json, "0.3.2", InstallKind::InnoSetup).unwrap();
        assert_eq!(
            installed,
            CheckOutcome::Available(UpdateInfo {
                version: "0.4.0".into(),
                tag_name: "v0.4.0".into(),
                asset_name: "Notes-Setup.exe".into(),
                asset_url: "https://github.com/WinThiha/gpui-notes/releases/download/v0.4.0/Notes-Setup.exe".into(),
                checksums_url: "https://github.com/WinThiha/gpui-notes/releases/download/v0.4.0/SHA256SUMS.txt".into(),
                install_kind: InstallKind::InnoSetup,
            })
        );

        let portable = parse_release_json(json, "0.3.2", InstallKind::Portable).unwrap();
        match portable {
            CheckOutcome::Available(info) => assert_eq!(info.asset_name, "notes.exe"),
            other => panic!("expected portable update, got {other:?}"),
        }

        assert_eq!(
            parse_release_json(json, "0.4.0", InstallKind::InnoSetup).unwrap(),
            CheckOutcome::UpToDate
        );

        let incomplete = r#"{"tag_name": "v0.5.0", "assets": []}"#;
        assert_eq!(
            parse_release_json(incomplete, "0.4.0", InstallKind::InnoSetup).unwrap(),
            CheckOutcome::UpToDate
        );
    }

    #[test]
    fn install_kind_detects_inno_uninstaller() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("notes.exe");
        File::create(&exe).unwrap();
        assert_eq!(detect_install_kind(&exe), InstallKind::Portable);

        File::create(dir.path().join("unins000.exe")).unwrap();
        assert_eq!(detect_install_kind(&exe), InstallKind::InnoSetup);
    }
}
