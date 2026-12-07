//! Cross-platform BYOK Google Drive OAuth 2.0 (PKCE loopback) and credential storage.

use std::fs;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use ureq::Agent;
use url::Url;

pub const DRIVE_FILE_SCOPE: &str = "https://www.googleapis.com/auth/drive.file";
pub const USERINFO_EMAIL_SCOPE: &str = "https://www.googleapis.com/auth/userinfo.email";

const GOOGLE_AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const GOOGLE_USERINFO_URL: &str = "https://www.googleapis.com/oauth2/v2/userinfo";
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(180);
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_CALLBACK_REQUEST_BYTES: usize = 16 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriveClientConfig {
    pub client_id: String,
    pub client_secret: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriveCredentials {
    pub client_id: String,
    pub client_secret: String,
    pub refresh_token: String,
}

#[derive(Clone, Debug)]
pub struct OAuthResult {
    pub credentials: DriveCredentials,
    pub access_token: String,
    pub expires_in_secs: u64,
    pub email: Option<String>,
}

#[derive(Deserialize)]
struct InstalledWrapper {
    installed: Option<RawClientFields>,
    client_id: Option<String>,
    client_secret: Option<String>,
}

#[derive(Deserialize)]
struct RawClientFields {
    client_id: Option<String>,
    client_secret: Option<String>,
}

#[derive(Deserialize)]
struct TokenSuccessResponse {
    access_token: String,
    expires_in: Option<u64>,
    refresh_token: Option<String>,
}

#[derive(Deserialize)]
struct TokenErrorResponse {
    error: Option<String>,
    error_description: Option<String>,
}

#[derive(Deserialize)]
struct UserInfoResponse {
    email: Option<String>,
}

/// Parses Google Cloud Console Desktop OAuth JSON (`{"installed": {...}}`) or
/// flat `{"client_id": ..., "client_secret": ...}` into [`DriveClientConfig`].
pub fn parse_google_credentials_json(raw: &str) -> io::Result<DriveClientConfig> {
    let parsed: InstalledWrapper = serde_json::from_str(raw).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Invalid Google OAuth credentials JSON: {err}"),
        )
    })?;

    let (raw_id, raw_secret) = if let Some(installed) = parsed.installed {
        (installed.client_id, installed.client_secret)
    } else {
        (parsed.client_id, parsed.client_secret)
    };

    let client_id = raw_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "Google OAuth credentials JSON is missing a non-empty client_id",
            )
        })?;
    let client_secret = raw_secret
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "Google OAuth credentials JSON is missing a non-empty client_secret",
            )
        })?;

    Ok(DriveClientConfig {
        client_id,
        client_secret,
    })
}

/// Persists Google Drive OAuth credentials atomically, encrypted with Windows
/// DPAPI on Windows or written with `0600` permissions on Unix.
pub fn save_credentials(path: &Path, creds: &DriveCredentials) -> io::Result<()> {
    let json = serde_json::to_vec_pretty(creds)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;

    #[cfg(windows)]
    let payload = dpapi_protect(&json)?;
    #[cfg(not(windows))]
    let payload = json;

    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    fs::create_dir_all(parent)?;

    let mut temp = tempfile::Builder::new()
        .prefix(".drive-creds-")
        .suffix(".tmp")
        .tempfile_in(parent)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
    }

    temp.write_all(&payload)?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|err| err.error)?;
    Ok(())
}

/// Loads persisted Google Drive credentials from `path`, returning `Ok(None)`
/// when the file does not exist.
pub fn load_credentials(path: &Path) -> io::Result<Option<DriveCredentials>> {
    let raw = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };

    #[cfg(windows)]
    let json_bytes = dpapi_unprotect(&raw)?;
    #[cfg(not(windows))]
    let json_bytes = raw;

    let creds: DriveCredentials = serde_json::from_slice(&json_bytes).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Failed to parse stored Drive credentials: {err}"),
        )
    })?;
    Ok(Some(creds))
}

/// Deletes stored credentials at `path`, ignoring [`io::ErrorKind::NotFound`].
pub fn delete_credentials(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// Runs an interactive OAuth 2.0 Authorization Code + PKCE flow against a
/// local loopback listener and exchanges the resulting code for tokens.
pub fn connect_interactive<F>(config: DriveClientConfig, open_browser: F) -> io::Result<OAuthResult>
where
    F: FnOnce(&str) -> io::Result<()>,
{
    let client_id = config.client_id.trim();
    let client_secret = config.client_secret.trim();
    if client_id.is_empty() || client_secret.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "client_id and client_secret must not be empty",
        ));
    }

    let code_verifier = generate_random_b64url(32)?;
    let code_challenge = pkce_s256_challenge(&code_verifier);
    let state = generate_random_b64url(24)?;

    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let redirect_uri = format!("http://127.0.0.1:{port}/callback");

    let auth_url = build_authorize_url(client_id, &redirect_uri, &code_challenge, &state)?;
    open_browser(auth_url.as_str())?;

    let code = wait_for_oauth_callback(&listener, port, &state, CALLBACK_TIMEOUT)?;

    let agent = build_http_agent();
    let token_resp = exchange_authorization_code(
        &agent,
        client_id,
        client_secret,
        &code,
        &code_verifier,
        &redirect_uri,
    )?;

    let refresh_token = token_resp
        .refresh_token
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "Google OAuth response did not include a refresh_token; revoke prior access and try reconnecting",
            )
        })?;

    let credentials = DriveCredentials {
        client_id: client_id.to_string(),
        client_secret: client_secret.to_string(),
        refresh_token,
    };
    let expires_in_secs = token_resp.expires_in.unwrap_or(3600);
    let email = fetch_userinfo_email(&agent, &token_resp.access_token);

    Ok(OAuthResult {
        credentials,
        access_token: token_resp.access_token,
        expires_in_secs,
        email,
    })
}

/// Refreshes an OAuth access token using the stored refresh token.
///
/// Returns `(access_token, expires_in_secs)`. If Google responds with
/// `invalid_grant`, returns [`io::ErrorKind::PermissionDenied`].
pub fn refresh_access_token(creds: &DriveCredentials) -> io::Result<(String, u64)> {
    let agent = build_http_agent();
    let mut response = agent
        .post(GOOGLE_TOKEN_URL)
        .send_form([
            ("client_id", creds.client_id.as_str()),
            ("client_secret", creds.client_secret.as_str()),
            ("refresh_token", creds.refresh_token.as_str()),
            ("grant_type", "refresh_token"),
        ])
        .map_err(map_ureq_error)?;

    let status = response.status().as_u16();
    let body = response
        .body_mut()
        .read_to_vec()
        .map_err(map_ureq_error)?;

    if (200..300).contains(&status) {
        let parsed: TokenSuccessResponse = serde_json::from_slice(&body).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Failed to parse token refresh response: {err}"),
            )
        })?;
        return Ok((parsed.access_token, parsed.expires_in.unwrap_or(3600)));
    }

    if let Ok(err_body) = serde_json::from_slice::<TokenErrorResponse>(&body) {
        if err_body.error.as_deref() == Some("invalid_grant") {
            let detail = err_body
                .error_description
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|s| format!(" ({s})"))
                .unwrap_or_default();
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "Google Drive session expired (for example, Testing-mode 7-day refresh token expiry) or was revoked{detail}. Please reconnect Google Drive."
                ),
            ));
        }
        let msg = err_body
            .error_description
            .or(err_body.error)
            .unwrap_or_else(|| format!("HTTP {status}"));
        return Err(io::Error::other(format!(
            "Failed to refresh Google Drive token ({status}): {msg}"
        )));
    }

    let raw = String::from_utf8_lossy(&body);
    Err(io::Error::other(format!(
        "Failed to refresh Google Drive token (HTTP {status}): {raw}"
    )))
}

fn generate_random_b64url(num_bytes: usize) -> io::Result<String> {
    let mut buf = vec![0u8; num_bytes];
    getrandom::fill(&mut buf).map_err(|err| io::Error::other(format!("OS RNG failed: {err}")))?;
    Ok(URL_SAFE_NO_PAD.encode(&buf))
}

fn pkce_s256_challenge(code_verifier: &str) -> String {
    let digest = Sha256::digest(code_verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

fn build_authorize_url(
    client_id: &str,
    redirect_uri: &str,
    code_challenge: &str,
    state: &str,
) -> io::Result<Url> {
    let mut url = Url::parse(GOOGLE_AUTH_URL)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
    let scope = format!("{DRIVE_FILE_SCOPE} {USERINFO_EMAIL_SCOPE}");
    url.query_pairs_mut()
        .append_pair("client_id", client_id)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("response_type", "code")
        .append_pair("scope", &scope)
        .append_pair("access_type", "offline")
        .append_pair("prompt", "consent")
        .append_pair("code_challenge", code_challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", state);
    Ok(url)
}

fn wait_for_oauth_callback(
    listener: &TcpListener,
    port: u16,
    expected_state: &str,
    timeout: Duration,
) -> io::Result<String> {
    listener.set_nonblocking(true)?;
    let deadline = Instant::now() + timeout;

    loop {
        match listener.accept() {
            Ok((mut stream, _)) => {
                if let Some(result) = handle_callback_connection(&mut stream, port, expected_state)?
                {
                    return result;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "Timed out waiting for Google OAuth callback",
                    ));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(err) => return Err(err),
        }
    }
}

fn handle_callback_connection(
    stream: &mut TcpStream,
    port: u16,
    expected_state: &str,
) -> io::Result<Option<io::Result<String>>> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;

    let request = match read_http_request(stream) {
        Ok(req) => req,
        Err(_) => return Ok(None),
    };

    let first_line = request.lines().next().unwrap_or("");
    let target = first_line.split_whitespace().nth(1).unwrap_or("/");
    let full_url = format!("http://127.0.0.1:{port}{target}");
    let parsed = match Url::parse(&full_url) {
        Ok(url) => url,
        Err(_) => {
            let _ = write_http_response(stream, 400, "Invalid request.");
            return Ok(None);
        }
    };

    if parsed.path() != "/callback" {
        let _ = write_http_response(stream, 404, "Not found.");
        return Ok(None);
    }

    let mut code = None;
    let mut state = None;
    let mut error = None;
    let mut error_description = None;

    for (key, value) in parsed.query_pairs() {
        match key.as_ref() {
            "code" => code = Some(value.into_owned()),
            "state" => state = Some(value.into_owned()),
            "error" => error = Some(value.into_owned()),
            "error_description" => error_description = Some(value.into_owned()),
            _ => {}
        }
    }

    if let Some(err_code) = error {
        let detail = error_description
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| err_code.clone());
        let _ = write_http_html(
            stream,
            400,
            "Google Drive Authorization Cancelled",
            "Authorization was not completed. You can close this tab and try again in Notes.",
        );
        return Ok(Some(Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("Google OAuth error ({err_code}): {detail}"),
        ))));
    }

    if state.as_deref() != Some(expected_state) {
        let _ = write_http_html(
            stream,
            400,
            "Invalid OAuth State",
            "Security verification failed (state mismatch). Please close this tab and retry.",
        );
        return Ok(Some(Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Google OAuth callback state mismatch",
        ))));
    }

    let Some(auth_code) = code.filter(|s| !s.is_empty()) else {
        let _ = write_http_html(
            stream,
            400,
            "Missing Authorization Code",
            "No authorization code was received. Please close this tab and retry.",
        );
        return Ok(Some(Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Google OAuth callback did not contain an authorization code",
        ))));
    };

    let _ = write_http_html(
        stream,
        200,
        "Connected to Notes",
        "Connected to Notes \u{2014} you can close this tab.",
    );
    Ok(Some(Ok(auth_code)))
}

fn read_http_request(stream: &mut TcpStream) -> io::Result<String> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..read]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() >= MAX_CALLBACK_REQUEST_BYTES {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn write_http_response(stream: &mut TcpStream, status: u16, body: &str) -> io::Result<()> {
    let reason = status_reason(status);
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes())?;
    stream.flush()
}

fn write_http_html(
    stream: &mut TcpStream,
    status: u16,
    title: &str,
    message: &str,
) -> io::Result<()> {
    let reason = status_reason(status);
    let body = format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>{title}</title>\
        <style>body{{font-family:system-ui,-apple-system,sans-serif;display:flex;align-items:center;\
        justify-content:center;min-height:100vh;margin:0;background:#f7f7f8;color:#1f2328;}}\
        .card{{background:#fff;border:1px solid #d0d7de;border-radius:12px;padding:28px 32px;\
        max-width:440px;box-shadow:0 4px 18px rgba(0,0,0,0.06);text-align:center;}}\
        h1{{font-size:18px;margin:0 0 8px;}}p{{font-size:14px;margin:0;color:#57606a;}}</style>\
        </head><body><div class=\"card\"><h1>{title}</h1><p>{message}</p></div></body></html>"
    );
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes())?;
    stream.flush()
}

fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        _ => "Error",
    }
}

fn build_http_agent() -> Agent {
    let config = Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(HTTP_TIMEOUT))
        .build();
    Agent::new_with_config(config)
}

fn exchange_authorization_code(
    agent: &Agent,
    client_id: &str,
    client_secret: &str,
    code: &str,
    code_verifier: &str,
    redirect_uri: &str,
) -> io::Result<TokenSuccessResponse> {
    let mut response = agent
        .post(GOOGLE_TOKEN_URL)
        .send_form([
            ("client_id", client_id),
            ("client_secret", client_secret),
            ("code", code),
            ("code_verifier", code_verifier),
            ("grant_type", "authorization_code"),
            ("redirect_uri", redirect_uri),
        ])
        .map_err(map_ureq_error)?;

    let status = response.status().as_u16();
    let body = response
        .body_mut()
        .read_to_vec()
        .map_err(map_ureq_error)?;

    if (200..300).contains(&status) {
        return serde_json::from_slice(&body).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Failed to parse Google token response: {err}"),
            )
        });
    }

    if let Ok(err_body) = serde_json::from_slice::<TokenErrorResponse>(&body) {
        let msg = err_body
            .error_description
            .or(err_body.error)
            .unwrap_or_else(|| format!("HTTP {status}"));
        return Err(io::Error::other(format!(
            "Failed to exchange OAuth code ({status}): {msg}"
        )));
    }

    let raw = String::from_utf8_lossy(&body);
    Err(io::Error::other(format!(
        "Failed to exchange OAuth code (HTTP {status}): {raw}"
    )))
}

fn fetch_userinfo_email(agent: &Agent, access_token: &str) -> Option<String> {
    let mut response = agent
        .get(GOOGLE_USERINFO_URL)
        .header("Authorization", &format!("Bearer {access_token}"))
        .call()
        .ok()?;
    if !(200..300).contains(&response.status().as_u16()) {
        return None;
    }
    let info: UserInfoResponse = response.body_mut().read_json().ok()?;
    info.email.filter(|s| !s.trim().is_empty())
}

fn map_ureq_error(err: ureq::Error) -> io::Error {
    match err {
        ureq::Error::Io(io_err) => io_err,
        other => io::Error::other(other.to_string()),
    }
}

#[cfg(windows)]
const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;

#[cfg(windows)]
#[repr(C)]
struct DataBlob {
    cb_data: u32,
    pb_data: *mut u8,
}

#[cfg(windows)]
#[link(name = "crypt32")]
unsafe extern "system" {
    fn CryptProtectData(
        data_in: *mut DataBlob,
        data_descr: *const u16,
        optional_entropy: *mut DataBlob,
        reserved: *mut std::ffi::c_void,
        prompt_struct: *mut std::ffi::c_void,
        flags: u32,
        data_out: *mut DataBlob,
    ) -> i32;

    fn CryptUnprotectData(
        data_in: *mut DataBlob,
        data_descr: *mut *mut u16,
        optional_entropy: *mut DataBlob,
        reserved: *mut std::ffi::c_void,
        prompt_struct: *mut std::ffi::c_void,
        flags: u32,
        data_out: *mut DataBlob,
    ) -> i32;
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn LocalFree(hmem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
}

#[cfg(windows)]
fn dpapi_protect(plaintext: &[u8]) -> io::Result<Vec<u8>> {
    let mut input = plaintext.to_vec();
    let mut in_blob = DataBlob {
        cb_data: u32::try_from(input.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Payload too large for DPAPI"))?,
        pb_data: input.as_mut_ptr(),
    };
    let mut out_blob = DataBlob {
        cb_data: 0,
        pb_data: std::ptr::null_mut(),
    };
    // SAFETY: `in_blob` points to `input` for its length, and `out_blob` is writable;
    // any buffer allocated by CryptProtectData is freed via LocalFree below.
    let ok = unsafe {
        CryptProtectData(
            &mut in_blob,
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let result = if out_blob.cb_data == 0 || out_blob.pb_data.is_null() {
        Vec::new()
    } else {
        // SAFETY: `out_blob.pb_data` is valid for `out_blob.cb_data` bytes until LocalFree.
        unsafe { std::slice::from_raw_parts(out_blob.pb_data, out_blob.cb_data as usize) }.to_vec()
    };
    if !out_blob.pb_data.is_null() {
        // SAFETY: `out_blob.pb_data` was allocated by CryptProtectData.
        unsafe {
            LocalFree(out_blob.pb_data.cast());
        }
    }
    Ok(result)
}

#[cfg(windows)]
fn dpapi_unprotect(ciphertext: &[u8]) -> io::Result<Vec<u8>> {
    let mut input = ciphertext.to_vec();
    let mut in_blob = DataBlob {
        cb_data: u32::try_from(input.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Payload too large for DPAPI"))?,
        pb_data: input.as_mut_ptr(),
    };
    let mut out_blob = DataBlob {
        cb_data: 0,
        pb_data: std::ptr::null_mut(),
    };
    // SAFETY: `in_blob` points to `input` for its length, and `out_blob` is writable;
    // any buffer allocated by CryptUnprotectData is freed via LocalFree below.
    let ok = unsafe {
        CryptUnprotectData(
            &mut in_blob,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let result = if out_blob.cb_data == 0 || out_blob.pb_data.is_null() {
        Vec::new()
    } else {
        // SAFETY: `out_blob.pb_data` is valid for `out_blob.cb_data` bytes until LocalFree.
        unsafe { std::slice::from_raw_parts(out_blob.pb_data, out_blob.cb_data as usize) }.to_vec()
    };
    if !out_blob.pb_data.is_null() {
        // SAFETY: `out_blob.pb_data` was allocated by CryptUnprotectData.
        unsafe {
            LocalFree(out_blob.pb_data.cast());
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_installed_and_flat_google_credentials_json() {
        let installed = r#"{
            "installed": {
                "client_id": "123.apps.googleusercontent.com",
                "project_id": "demo",
                "auth_uri": "https://accounts.google.com/o/oauth2/auth",
                "token_uri": "https://oauth2.googleapis.com/token",
                "client_secret": "GOCSPX-secret"
            }
        }"#;
        let cfg = parse_google_credentials_json(installed).unwrap();
        assert_eq!(
            cfg,
            DriveClientConfig {
                client_id: "123.apps.googleusercontent.com".to_string(),
                client_secret: "GOCSPX-secret".to_string(),
            }
        );

        let flat = r#"{"client_id": " abc ", "client_secret": " xyz "}"#;
        let cfg_flat = parse_google_credentials_json(flat).unwrap();
        assert_eq!(
            cfg_flat,
            DriveClientConfig {
                client_id: "abc".to_string(),
                client_secret: "xyz".to_string(),
            }
        );
    }

    #[test]
    fn rejects_invalid_or_empty_google_credentials_json() {
        assert!(parse_google_credentials_json("not json").is_err());
        assert!(parse_google_credentials_json(r#"{"installed":{"client_id":"","client_secret":"x"}}"#).is_err());
        assert!(parse_google_credentials_json(r#"{"client_id":"x"}"#).is_err());
    }

    #[test]
    fn pkce_s256_challenge_matches_rfc7636_format() {
        // RFC 7636 Appendix B test vector
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let challenge = pkce_s256_challenge(verifier);
        assert_eq!(challenge, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
        assert!(!challenge.contains('='));
        assert!(!challenge.contains('+'));
        assert!(!challenge.contains('/'));

        let random_verifier = generate_random_b64url(32).unwrap();
        assert_eq!(random_verifier.len(), 43);
        let random_challenge = pkce_s256_challenge(&random_verifier);
        assert_eq!(random_challenge.len(), 43);
        assert!(random_challenge
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
    }

    #[test]
    fn credentials_save_load_delete_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("drive-creds.bin");

        assert_eq!(load_credentials(&path).unwrap(), None);

        let creds = DriveCredentials {
            client_id: "client-1".to_string(),
            client_secret: "secret-1".to_string(),
            refresh_token: "refresh-1".to_string(),
        };
        save_credentials(&path, &creds).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let loaded = load_credentials(&path).unwrap();
        assert_eq!(loaded.as_ref(), Some(&creds));

        delete_credentials(&path).unwrap();
        assert_eq!(load_credentials(&path).unwrap(), None);
        delete_credentials(&path).unwrap();
    }

    #[test]
    fn loopback_callback_validates_state_and_extracts_code() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let handle = std::thread::spawn(move || {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
            stream
                .write_all(b"GET /favicon.ico HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .unwrap();
            let mut resp = String::new();
            stream.read_to_string(&mut resp).unwrap();
            assert!(resp.starts_with("HTTP/1.1 404"));

            let mut stream2 = TcpStream::connect(("127.0.0.1", port)).unwrap();
            stream2
                .write_all(
                    b"GET /callback?code=auth-code-123&state=expected-state HTTP/1.1\r\nHost: localhost\r\n\r\n",
                )
                .unwrap();
            let mut resp2 = String::new();
            stream2.read_to_string(&mut resp2).unwrap();
            assert!(resp2.starts_with("HTTP/1.1 200"));
            assert!(resp2.contains("Connected to Notes"));
        });

        let code =
            wait_for_oauth_callback(&listener, port, "expected-state", Duration::from_secs(5))
                .unwrap();
        assert_eq!(code, "auth-code-123");
        handle.join().unwrap();
    }
}
