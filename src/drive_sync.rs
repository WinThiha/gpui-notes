//! Cross-platform Google Drive v3 client and 3-way mirror sync engine.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use ureq::Agent;

use crate::store::{hash_revision, is_link, lock_vault_writes};

pub const STATE_FILE_NAME: &str = ".drive-sync-state.json";
const SYNC_LOCK_FILE_NAME: &str = ".drive-sync.lock";

const DRIVE_API_BASE: &str = "https://www.googleapis.com/drive/v3";
const DRIVE_UPLOAD_BASE: &str = "https://www.googleapis.com/upload/drive/v3";
const FOLDER_MIME_TYPE: &str = "application/vnd.google-apps.folder";
const FILE_FIELDS: &str = "id,name,parents,mimeType,trashed,md5Checksum,modifiedTime";
const HTTP_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_DOWNLOAD_BYTES: u64 = 64 * 1024 * 1024;
const MAX_RETRY_ATTEMPTS: usize = 4;
const MAX_CONFLICT_FILENAME_BYTES: usize = 200;
const MAX_CONFLICT_ATTEMPTS: u32 = 1000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteItem {
    pub id: String,
    pub name: String,
    pub parent_id: Option<String>,
    pub is_folder: bool,
    pub trashed: bool,
    pub md5_checksum: Option<String>,
    pub modified_time: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DriveSyncReport {
    pub folder_id: String,
    pub pulled: usize,
    pub pushed: usize,
    pub deleted_local: usize,
    pub deleted_remote: usize,
    pub conflicts: usize,
}

pub trait DriveApi: Send + Sync {
    fn find_or_create_root_folder(&self, name: &str, hint_id: Option<&str>) -> io::Result<String>;
    fn list_children(&self, folder_id: &str) -> io::Result<Vec<RemoteItem>>;
    fn get_start_page_token(&self) -> io::Result<String>;
    fn list_changes(&self, page_token: &str) -> io::Result<(Vec<RemoteItem>, String)>;
    fn download_file(&self, file_id: &str) -> io::Result<Vec<u8>>;
    fn create_folder(&self, parent_id: &str, name: &str) -> io::Result<RemoteItem>;
    fn create_file(&self, parent_id: &str, name: &str, content: &[u8]) -> io::Result<RemoteItem>;
    fn update_file(&self, file_id: &str, content: &[u8]) -> io::Result<RemoteItem>;
    fn trash_file(&self, file_id: &str) -> io::Result<()>;
}

/// Google Drive v3 HTTP client backed by `ureq`.
#[derive(Clone, Debug)]
pub struct HttpDriveApi {
    agent: Agent,
    access_token: String,
    api_base: String,
    upload_base: String,
    retry_base_delay: Duration,
}

impl HttpDriveApi {
    pub fn new(access_token: impl Into<String>) -> Self {
        Self::with_base_urls(access_token, DRIVE_API_BASE, DRIVE_UPLOAD_BASE)
    }

    pub fn with_base_urls(
        access_token: impl Into<String>,
        api_base: impl Into<String>,
        upload_base: impl Into<String>,
    ) -> Self {
        let config = Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(HTTP_TIMEOUT))
            .build();
        Self {
            agent: Agent::new_with_config(config),
            access_token: access_token.into(),
            api_base: api_base.into().trim_end_matches('/').to_string(),
            upload_base: upload_base.into().trim_end_matches('/').to_string(),
            retry_base_delay: Duration::from_millis(500),
        }
    }

    #[cfg(test)]
    fn with_retry_delay(mut self, delay: Duration) -> Self {
        self.retry_base_delay = delay;
        self
    }

    fn auth_header(&self) -> String {
        format!("Bearer {}", self.access_token)
    }

    fn execute_with_retry<F>(&self, mut make_request: F) -> io::Result<(u16, Vec<u8>)>
    where
        F: FnMut() -> Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    {
        let mut backoff = self.retry_base_delay;
        for attempt in 0..MAX_RETRY_ATTEMPTS {
            match make_request() {
                Ok(mut response) => {
                    let status = response.status().as_u16();
                    let retry_after = response
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.trim().parse::<u64>().ok())
                        .map(|secs| Duration::from_secs(secs.min(10)));

                    let body = response
                        .body_mut()
                        .with_config()
                        .limit(MAX_DOWNLOAD_BYTES)
                        .read_to_vec()
                        .map_err(map_ureq_error)?;

                    let is_retryable = status == 429
                        || (500..=599).contains(&status)
                        || (status == 403 && is_rate_limit_body(&body));

                    if is_retryable && attempt + 1 < MAX_RETRY_ATTEMPTS {
                        thread::sleep(retry_after.unwrap_or(backoff));
                        backoff = (backoff * 2).min(Duration::from_secs(10));
                        continue;
                    }

                    if (200..300).contains(&status) {
                        return Ok((status, body));
                    }
                    return Err(map_drive_http_error(status, &body));
                }
                Err(err) => {
                    if is_transient_ureq_error(&err) && attempt + 1 < MAX_RETRY_ATTEMPTS {
                        thread::sleep(backoff);
                        backoff = (backoff * 2).min(Duration::from_secs(10));
                        continue;
                    }
                    return Err(map_ureq_error(err));
                }
            }
        }
        Err(io::Error::other("Exhausted Google Drive API retries"))
    }

    fn execute_idempotent_create<F>(
        &self,
        generated_id: &str,
        mut make_request: F,
    ) -> io::Result<RemoteItem>
    where
        F: FnMut() -> Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    {
        let mut backoff = self.retry_base_delay;
        for attempt in 0..MAX_RETRY_ATTEMPTS {
            match make_request() {
                Ok(mut response) => {
                    let status = response.status().as_u16();
                    let retry_after = response
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.trim().parse::<u64>().ok())
                        .map(|secs| Duration::from_secs(secs.min(10)));

                    let body = response
                        .body_mut()
                        .with_config()
                        .limit(MAX_DOWNLOAD_BYTES)
                        .read_to_vec()
                        .map_err(map_ureq_error)?;

                    if (200..300).contains(&status) {
                        let created: DriveFileJson = parse_json(&body)?;
                        return Ok(created.into_remote_item());
                    }

                    if status == 409 || is_already_exists_body(&body) {
                        return self.get_file_metadata(generated_id);
                    }

                    let is_retryable = status == 429
                        || (500..=599).contains(&status)
                        || (status == 403 && is_rate_limit_body(&body));

                    if is_retryable {
                        if attempt + 1 < MAX_RETRY_ATTEMPTS {
                            thread::sleep(retry_after.unwrap_or(backoff));
                            backoff = (backoff * 2).min(Duration::from_secs(10));
                            continue;
                        }
                        if let Ok(existing) = self.get_file_metadata(generated_id) {
                            return Ok(existing);
                        }
                    }

                    return Err(map_drive_http_error(status, &body));
                }
                Err(err) => {
                    if is_transient_ureq_error(&err) {
                        if attempt + 1 < MAX_RETRY_ATTEMPTS {
                            thread::sleep(backoff);
                            backoff = (backoff * 2).min(Duration::from_secs(10));
                            continue;
                        }
                        if let Ok(existing) = self.get_file_metadata(generated_id) {
                            return Ok(existing);
                        }
                    }
                    return Err(map_ureq_error(err));
                }
            }
        }
        Err(io::Error::other("Exhausted Google Drive API retries"))
    }

    fn generate_drive_id(&self) -> io::Result<String> {
        let url = format!("{}/files/generateIds", self.api_base);
        let (_, body) = self.execute_with_retry(|| {
            self.agent
                .get(&url)
                .header("Authorization", &self.auth_header())
                .query("count", "1")
                .query("space", "drive")
                .call()
        })?;
        let parsed: GenerateIdsJson = parse_json(&body)?;
        parsed
            .ids
            .into_iter()
            .find(|id| !id.trim().is_empty())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Google Drive generateIds returned no file ID",
                )
            })
    }

    fn get_file_metadata(&self, file_id: &str) -> io::Result<RemoteItem> {
        let url = format!("{}/files/{}", self.api_base, url_encode_segment(file_id));
        let (_, body) = self.execute_with_retry(|| {
            self.agent
                .get(&url)
                .header("Authorization", &self.auth_header())
                .query("fields", FILE_FIELDS)
                .call()
        })?;
        let item: DriveFileJson = parse_json(&body)?;
        Ok(item.into_remote_item())
    }
}

impl DriveApi for HttpDriveApi {
    fn find_or_create_root_folder(&self, name: &str, hint_id: Option<&str>) -> io::Result<String> {
        if let Some(id) = hint_id.map(str::trim).filter(|s| !s.is_empty()) {
            let url = format!("{}/files/{}", self.api_base, url_encode_segment(id));
            match self.execute_with_retry(|| {
                self.agent
                    .get(&url)
                    .header("Authorization", &self.auth_header())
                    .query("fields", FILE_FIELDS)
                    .call()
            }) {
                Ok((_, body)) => {
                    let raw: DriveFileJson = parse_json(&body)?;
                    if !raw.trashed
                        && raw.mime_type.as_deref() == Some(FOLDER_MIME_TYPE)
                        && raw.name == name
                    {
                        return Ok(raw.id);
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }

        let escaped_name = escape_drive_query(name);
        let query = format!(
            "mimeType = '{FOLDER_MIME_TYPE}' and name = '{escaped_name}' and 'root' in parents and trashed = false"
        );
        let list_url = format!("{}/files", self.api_base);
        let list_fields = format!("files({FILE_FIELDS})");
        let (_, body) = self.execute_with_retry(|| {
            self.agent
                .get(&list_url)
                .header("Authorization", &self.auth_header())
                .query("q", &query)
                .query("fields", &list_fields)
                .query("pageSize", "10")
                .query("spaces", "drive")
                .call()
        })?;
        let parsed: DriveFileListJson = parse_json(&body)?;
        if let Some(existing) = parsed.files.into_iter().find(|f| !f.trashed) {
            return Ok(existing.id);
        }

        let generated_id = self.generate_drive_id()?;
        let create_url = format!("{}/files", self.api_base);
        let payload = serde_json::json!({
            "id": generated_id,
            "name": name,
            "mimeType": FOLDER_MIME_TYPE,
        });
        let payload_bytes = serde_json::to_vec(&payload).map_err(io::Error::other)?;
        let created = self.execute_idempotent_create(&generated_id, || {
            self.agent
                .post(&create_url)
                .header("Authorization", &self.auth_header())
                .header("Content-Type", "application/json; charset=UTF-8")
                .query("fields", FILE_FIELDS)
                .send(&payload_bytes)
        })?;
        Ok(created.id)
    }

    fn list_children(&self, folder_id: &str) -> io::Result<Vec<RemoteItem>> {
        let escaped_id = escape_drive_query(folder_id);
        let query = format!("'{escaped_id}' in parents and trashed = false");
        let list_url = format!("{}/files", self.api_base);
        let list_fields = format!("nextPageToken,files({FILE_FIELDS})");

        let mut items = Vec::new();
        let mut page_token: Option<String> = None;
        loop {
            let token_ref = page_token.as_deref();
            let (_, body) = self.execute_with_retry(|| {
                let mut req = self
                    .agent
                    .get(&list_url)
                    .header("Authorization", &self.auth_header())
                    .query("q", &query)
                    .query("fields", &list_fields)
                    .query("pageSize", "1000")
                    .query("spaces", "drive");
                if let Some(token) = token_ref {
                    req = req.query("pageToken", token);
                }
                req.call()
            })?;
            let parsed: DriveFileListJson = parse_json(&body)?;
            items.extend(parsed.files.into_iter().map(DriveFileJson::into_remote_item));
            match parsed.next_page_token.filter(|s| !s.is_empty()) {
                Some(next) => page_token = Some(next),
                None => break,
            }
        }
        Ok(items)
    }

    fn get_start_page_token(&self) -> io::Result<String> {
        let url = format!("{}/changes/startPageToken", self.api_base);
        let (_, body) = self.execute_with_retry(|| {
            self.agent
                .get(&url)
                .header("Authorization", &self.auth_header())
                .query("supportsAllDrives", "false")
                .call()
        })?;
        let parsed: StartPageTokenJson = parse_json(&body)?;
        Ok(parsed.start_page_token)
    }

    fn list_changes(&self, page_token: &str) -> io::Result<(Vec<RemoteItem>, String)> {
        let url = format!("{}/changes", self.api_base);
        let fields = format!(
            "nextPageToken,newStartPageToken,changes(fileId,removed,file({FILE_FIELDS}))"
        );
        let mut items = Vec::new();
        let mut cursor = page_token.to_string();

        loop {
            let current = cursor.clone();
            let (_, body) = self.execute_with_retry(|| {
                self.agent
                    .get(&url)
                    .header("Authorization", &self.auth_header())
                    .query("pageToken", &current)
                    .query("fields", &fields)
                    .query("pageSize", "1000")
                    .query("includeRemoved", "true")
                    .query("spaces", "drive")
                    .call()
            })?;
            let parsed: ChangesListJson = parse_json(&body)?;
            for change in parsed.changes {
                if let Some(file) = change.file {
                    let mut item = file.into_remote_item();
                    if change.removed {
                        item.trashed = true;
                    }
                    items.push(item);
                } else if change.removed
                    && let Some(file_id) = change.file_id.filter(|s| !s.is_empty())
                {
                    items.push(RemoteItem {
                        id: file_id,
                        name: String::new(),
                        parent_id: None,
                        is_folder: false,
                        trashed: true,
                        md5_checksum: None,
                        modified_time: None,
                    });
                }
            }

            if let Some(next) = parsed.next_page_token.filter(|s| !s.is_empty()) {
                cursor = next;
                continue;
            }

            let new_token = parsed
                .new_start_page_token
                .filter(|s| !s.is_empty())
                .unwrap_or(cursor);
            return Ok((items, new_token));
        }
    }

    fn download_file(&self, file_id: &str) -> io::Result<Vec<u8>> {
        let url = format!("{}/files/{}", self.api_base, url_encode_segment(file_id));
        let (_, body) = self.execute_with_retry(|| {
            self.agent
                .get(&url)
                .header("Authorization", &self.auth_header())
                .query("alt", "media")
                .call()
        })?;
        Ok(body)
    }

    fn create_folder(&self, parent_id: &str, name: &str) -> io::Result<RemoteItem> {
        let generated_id = self.generate_drive_id()?;
        let url = format!("{}/files", self.api_base);
        let payload = serde_json::json!({
            "id": generated_id,
            "name": name,
            "mimeType": FOLDER_MIME_TYPE,
            "parents": [parent_id],
        });
        let payload_bytes = serde_json::to_vec(&payload).map_err(io::Error::other)?;
        self.execute_idempotent_create(&generated_id, || {
            self.agent
                .post(&url)
                .header("Authorization", &self.auth_header())
                .header("Content-Type", "application/json; charset=UTF-8")
                .query("fields", FILE_FIELDS)
                .send(&payload_bytes)
        })
    }

    fn create_file(&self, parent_id: &str, name: &str, content: &[u8]) -> io::Result<RemoteItem> {
        let generated_id = self.generate_drive_id()?;
        let boundary = random_boundary()?;
        let metadata = serde_json::json!({
            "id": generated_id,
            "name": name,
            "parents": [parent_id],
        });
        let metadata_json = serde_json::to_string(&metadata).map_err(io::Error::other)?;
        let content_type = note_mime_type(name);

        let mut multipart = Vec::with_capacity(metadata_json.len() + content.len() + 256);
        write!(
            multipart,
            "--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{metadata_json}\r\n--{boundary}\r\nContent-Type: {content_type}\r\n\r\n"
        )?;
        multipart.extend_from_slice(content);
        write!(multipart, "\r\n--{boundary}--\r\n")?;

        let header_ct = format!("multipart/related; boundary={boundary}");
        let url = format!("{}/files", self.upload_base);
        self.execute_idempotent_create(&generated_id, || {
            self.agent
                .post(&url)
                .header("Authorization", &self.auth_header())
                .header("Content-Type", &header_ct)
                .query("uploadType", "multipart")
                .query("fields", FILE_FIELDS)
                .send(&multipart)
        })
    }

    fn update_file(&self, file_id: &str, content: &[u8]) -> io::Result<RemoteItem> {
        let url = format!("{}/files/{}", self.upload_base, url_encode_segment(file_id));
        let (_, body) = self.execute_with_retry(|| {
            self.agent
                .patch(&url)
                .header("Authorization", &self.auth_header())
                .header("Content-Type", "application/octet-stream")
                .query("uploadType", "media")
                .query("fields", FILE_FIELDS)
                .send(content)
        })?;
        let updated: DriveFileJson = parse_json(&body)?;
        Ok(updated.into_remote_item())
    }

    fn trash_file(&self, file_id: &str) -> io::Result<()> {
        let url = format!("{}/files/{}", self.api_base, url_encode_segment(file_id));
        let payload = br#"{"trashed":true}"#;
        match self.execute_with_retry(|| {
            self.agent
                .patch(&url)
                .header("Authorization", &self.auth_header())
                .header("Content-Type", "application/json; charset=UTF-8")
                .send(payload.as_slice())
        }) {
            Ok(_) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DriveFileJson {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    parents: Vec<String>,
    mime_type: Option<String>,
    #[serde(default)]
    trashed: bool,
    md5_checksum: Option<String>,
    modified_time: Option<String>,
}

impl DriveFileJson {
    fn into_remote_item(self) -> RemoteItem {
        let is_folder = self.mime_type.as_deref() == Some(FOLDER_MIME_TYPE);
        RemoteItem {
            id: self.id,
            name: self.name,
            parent_id: self.parents.into_iter().next(),
            is_folder,
            trashed: self.trashed,
            md5_checksum: self.md5_checksum,
            modified_time: self.modified_time,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DriveFileListJson {
    #[serde(default)]
    files: Vec<DriveFileJson>,
    next_page_token: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StartPageTokenJson {
    start_page_token: String,
}

#[derive(Deserialize)]
struct GenerateIdsJson {
    #[serde(default)]
    ids: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChangesListJson {
    #[serde(default)]
    changes: Vec<DriveChangeJson>,
    next_page_token: Option<String>,
    new_start_page_token: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DriveChangeJson {
    file_id: Option<String>,
    #[serde(default)]
    removed: bool,
    file: Option<DriveFileJson>,
}

#[derive(Deserialize)]
struct DriveErrorEnvelope {
    error: Option<DriveErrorBody>,
}

#[derive(Deserialize)]
struct DriveErrorBody {
    message: Option<String>,
    #[serde(default)]
    errors: Vec<DriveErrorReason>,
}

#[derive(Deserialize)]
struct DriveErrorReason {
    reason: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct SyncState {
    folder_id: String,
    #[serde(default)]
    folder_name: Option<String>,
    #[serde(default)]
    account_email: Option<String>,
    start_page_token: Option<String>,
    #[serde(default)]
    files: BTreeMap<String, FileSyncState>,
    #[serde(default)]
    folders: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct FileSyncState {
    remote_id: String,
    local_sha256: String,
    remote_md5: Option<String>,
    remote_modified_time: Option<String>,
}

impl FileSyncState {
    fn from_remote(local_sha256: String, item: &RemoteItem) -> Self {
        Self {
            remote_id: item.id.clone(),
            local_sha256,
            remote_md5: item.md5_checksum.clone(),
            remote_modified_time: item.modified_time.clone(),
        }
    }
}

/// Stamps the owning Google account email and folder name into the mirror's sync state
/// so a subsequent reconnect can safely determine whether to reuse the preserved mirror.
pub fn record_mirror_account(
    mirror_dir: &Path,
    folder_name: &str,
    account_email: Option<&str>,
) -> io::Result<()> {
    if !mirror_dir.exists() {
        return Ok(());
    }
    let canonical_mirror = verify_mirror_dir(mirror_dir)?;
    let _sync_lock = lock_drive_sync(&canonical_mirror)?;
    let state_path = canonical_mirror.join(STATE_FILE_NAME);
    verify_state_file_not_link(&state_path)?;
    let mut state = load_sync_state(&state_path)?;
    if state.folder_name.is_none() {
        state.folder_name = Some(folder_name.to_string());
    }
    if let Some(email) = account_email {
        state.account_email = Some(email.to_string());
    }
    save_sync_state(mirror_dir, &state)
}

/// Prepares `mirror_dir` for a Google Drive connection without deleting unsynced local notes.
///
/// - If `mirror_dir` does not exist, creates it and returns `Ok(None)`.
/// - If `mirror_dir` belongs to the same `account_email` and `folder_name` (or contains no user files),
///   reuses it in place and returns `Ok(None)`.
/// - Otherwise, moves the existing mirror to a recoverable sibling backup directory, creates a fresh
///   `mirror_dir`, and returns `Ok(Some(backup_path))`.
pub fn prepare_mirror_for_connect(
    mirror_dir: &Path,
    folder_name: &str,
    account_email: Option<&str>,
) -> io::Result<Option<PathBuf>> {
    let mut backup_path = None;
    if mirror_dir.exists() {
        let canonical_mirror = verify_mirror_dir(mirror_dir)?;
        let _sync_lock = lock_drive_sync(&canonical_mirror)?;
        let has_user_entries = fs::read_dir(&canonical_mirror)?.any(|entry| {
            entry.ok().is_some_and(|e| {
                let name = e.file_name();
                name != OsStr::new(STATE_FILE_NAME)
                    && name != OsStr::new(SYNC_LOCK_FILE_NAME)
                    && name != OsStr::new(".notes-write.lock")
            })
        });
        let state_path = canonical_mirror.join(STATE_FILE_NAME);
        let state_matches = match verify_state_file_not_link(&state_path)
            .and_then(|()| load_sync_state(&state_path))
        {
            Ok(state) => {
                state.folder_name.as_deref() == Some(folder_name)
                    && account_email.is_some()
                    && state.account_email.as_deref() == account_email
            }
            Err(_) => false,
        };

        if !has_user_entries {
            if !state_matches && state_path.exists() {
                let _ = fs::remove_file(&state_path);
            }
            drop(_sync_lock);
            record_mirror_account(mirror_dir, folder_name, account_email)?;
            return Ok(None);
        }

        if state_matches {
            return Ok(None);
        }

        // Release the lock file handle before renaming the mirror directory on Windows.
        drop(_sync_lock);
        let target_backup = next_backup_mirror_path(mirror_dir)?;
        fs::rename(mirror_dir, &target_backup)?;
        backup_path = Some(target_backup);
    }

    ensure_mirror_dir(mirror_dir)?;
    record_mirror_account(mirror_dir, folder_name, account_email)?;
    Ok(backup_path)
}

fn next_backup_mirror_path(mirror_dir: &Path) -> io::Result<PathBuf> {
    let parent = mirror_dir.parent().ok_or_else(|| {
        invalid_mirror_path(format!(
            "Drive mirror has no parent directory: {}",
            mirror_dir.display()
        ))
    })?;
    let base_name = mirror_dir
        .file_name()
        .and_then(OsStr::to_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("drive-mirror");
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    for idx in 0..1000u32 {
        let candidate_name = if idx == 0 {
            format!("{base_name}-backup-{ts}")
        } else {
            format!("{base_name}-backup-{ts}-{idx}")
        };
        let candidate = parent.join(candidate_name);
        if !candidate.exists() {
            return Ok(candidate);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("Could not allocate backup directory for {}", mirror_dir.display()),
    ))
}

struct LocalFile {
    bytes: Vec<u8>,
    sha256: String,
}

#[derive(Clone, Debug)]
enum RemoteFileEvent {
    Updated(RemoteItem),
    Trashed,
}

/// Reconciles `mirror_dir` with the remote Google Drive folder `folder_name`.
pub fn sync_once(
    api: &dyn DriveApi,
    mirror_dir: &Path,
    folder_name: &str,
    folder_id_hint: Option<&str>,
) -> io::Result<DriveSyncReport> {
    sync_once_with_options(api, mirror_dir, folder_name, folder_id_hint, None, None)
}

/// Reconciles `mirror_dir` with the remote Google Drive folder `folder_name`,
/// optionally coordinating local filesystem mutations with `vault_lock_root`
/// and stopping promptly when `cancel` is signalled.
pub fn sync_once_with_options(
    api: &dyn DriveApi,
    mirror_dir: &Path,
    folder_name: &str,
    folder_id_hint: Option<&str>,
    vault_lock_root: Option<&Path>,
    cancel: Option<&AtomicBool>,
) -> io::Result<DriveSyncReport> {
    check_cancelled(cancel)?;
    let canonical_mirror = ensure_mirror_dir(mirror_dir)?;
    let _sync_lock = lock_drive_sync(&canonical_mirror)?;
    let state_path = canonical_mirror.join(STATE_FILE_NAME);
    verify_state_file_not_link(&state_path)?;
    let mut state = load_sync_state(&state_path)?;

    let destination_changed = state
        .folder_name
        .as_deref()
        .is_some_and(|prev| prev != folder_name);

    let explicit_hint = folder_id_hint.map(str::trim).filter(|s| !s.is_empty());
    let hint = if destination_changed {
        explicit_hint
    } else {
        explicit_hint.or_else(|| (!state.folder_id.is_empty()).then_some(state.folder_id.as_str()))
    };

    check_cancelled(cancel)?;
    let folder_id = api.find_or_create_root_folder(folder_name, hint)?;
    check_cancelled(cancel)?;

    let is_bootstrap =
        destination_changed || state.start_page_token.is_none() || state.folder_id != folder_id;

    if destination_changed || state.folder_id != folder_id {
        state = SyncState {
            folder_id: folder_id.clone(),
            folder_name: Some(folder_name.to_string()),
            account_email: state.account_email.clone(),
            ..Default::default()
        };
    } else {
        state.folder_name = Some(folder_name.to_string());
    }

    let tracked_staging_dirs: BTreeSet<String> = state
        .folders
        .keys()
        .filter_map(|rel| rel.split('/').next())
        .filter(|seg| seg.starts_with(".drive-sync-move-"))
        .map(str::to_string)
        .collect();

    let mut local_dirs = BTreeSet::new();
    let mut local_files = BTreeMap::new();
    scan_local_mirror(
        mirror_dir,
        &canonical_mirror,
        "",
        &tracked_staging_dirs,
        &mut local_dirs,
        &mut local_files,
        cancel,
    )?;

    let mut report = DriveSyncReport {
        folder_id: folder_id.clone(),
        ..Default::default()
    };

    if is_bootstrap {
        check_cancelled(cancel)?;
        let start_token = api.get_start_page_token()?;
        let mut remote_folders = BTreeMap::new();
        let mut remote_files = BTreeMap::new();
        collect_remote_tree(
            api,
            &folder_id,
            "",
            &mut remote_folders,
            &mut remote_files,
            cancel,
        )?;

        check_cancelled(cancel)?;
        if !remote_folders.is_empty() {
            let _lock = acquire_write_lock(mirror_dir, vault_lock_root)?;
            for rel_dir in remote_folders.keys() {
                check_cancelled(cancel)?;
                ensure_confined_dir(mirror_dir, rel_dir)?;
            }
        }
        state.folders = remote_folders;
        state.files.clear();

        let all_paths: BTreeSet<String> = local_files
            .keys()
            .chain(remote_files.keys())
            .cloned()
            .collect();

        for rel_path in all_paths {
            check_cancelled(cancel)?;
            let local = local_files.get(&rel_path);
            let remote = remote_files.get(&rel_path);
            match (local, remote) {
                (None, Some(item)) => {
                    let bytes = api.download_file(&item.id)?;
                    check_cancelled(cancel)?;
                    let sha = hash_revision(&bytes);
                    apply_remote_pull_or_conflict(
                        api,
                        mirror_dir,
                        vault_lock_root,
                        &folder_id,
                        &mut state,
                        &local_files,
                        &mut report,
                        &rel_path,
                        None,
                        item,
                        &bytes,
                        &sha,
                    )?;
                }
                (Some(local_file), None) => {
                    let uploaded = upload_new_local_file(
                        api,
                        &folder_id,
                        &mut state.folders,
                        &rel_path,
                        &local_file.bytes,
                    )?;
                    state.files.insert(
                        rel_path,
                        FileSyncState::from_remote(local_file.sha256.clone(), &uploaded),
                    );
                    report.pushed += 1;
                }
                (Some(local_file), Some(item)) => {
                    let remote_bytes = api.download_file(&item.id)?;
                    check_cancelled(cancel)?;
                    let remote_sha = hash_revision(&remote_bytes);
                    if remote_sha == local_file.sha256 {
                        state
                            .files
                            .insert(rel_path, FileSyncState::from_remote(remote_sha, item));
                    } else {
                        apply_remote_pull_or_conflict(
                            api,
                            mirror_dir,
                            vault_lock_root,
                            &folder_id,
                            &mut state,
                            &local_files,
                            &mut report,
                            &rel_path,
                            None,
                            item,
                            &remote_bytes,
                            &remote_sha,
                        )?;
                    }
                }
                (None, None) => {}
            }
        }

        for rel_dir in &local_dirs {
            check_cancelled(cancel)?;
            ensure_remote_folder(api, &folder_id, &mut state.folders, rel_dir)?;
        }

        check_cancelled(cancel)?;
        state.start_page_token = Some(start_token);
        save_sync_state(mirror_dir, &state)?;
        return Ok(report);
    }

    let current_token = state
        .start_page_token
        .clone()
        .expect("non-bootstrap sync has start_page_token");
    check_cancelled(cancel)?;
    let (changes, next_token) = api.list_changes(&current_token)?;
    check_cancelled(cancel)?;

    let (mut folder_id_to_path, newly_added_pairs, mut trashed_folder_paths) =
        apply_remote_folder_changes(
            mirror_dir,
            vault_lock_root,
            &folder_id,
            &mut state,
            &mut local_dirs,
            &mut local_files,
            &changes,
            cancel,
        )?;

    let mut newly_added_dirs: Vec<String> = newly_added_pairs
        .iter()
        .map(|(_, rel)| rel.clone())
        .collect();
    let newly_added_dir_set: BTreeSet<String> = newly_added_dirs.iter().cloned().collect();

    let mut imported_folders: BTreeMap<String, String> = BTreeMap::new();
    let mut imported_files: BTreeMap<String, RemoteItem> = BTreeMap::new();
    for (new_folder_id, rel_dir) in &newly_added_pairs {
        let parent_also_new = rel_dir
            .rsplit_once('/')
            .is_some_and(|(parent, _)| newly_added_dir_set.contains(parent));
        if parent_also_new {
            continue;
        }
        collect_remote_tree(
            api,
            new_folder_id,
            rel_dir,
            &mut imported_folders,
            &mut imported_files,
            cancel,
        )?;
    }
    if !imported_folders.is_empty() {
        check_cancelled(cancel)?;
        let _lock = acquire_write_lock(mirror_dir, vault_lock_root)?;
        for (sub_rel, sub_id) in imported_folders {
            check_cancelled(cancel)?;
            ensure_confined_dir(mirror_dir, &sub_rel)?;
            state.folders.insert(sub_rel.clone(), sub_id.clone());
            folder_id_to_path.insert(sub_id, sub_rel.clone());
            if !newly_added_dirs.contains(&sub_rel) {
                newly_added_dirs.push(sub_rel);
            }
        }
    }

    let mut tracked_id_to_path: HashMap<String, String> = state
        .files
        .iter()
        .map(|(path, entry)| (entry.remote_id.clone(), path.clone()))
        .collect();

    let mut remote_events: BTreeMap<String, RemoteFileEvent> = BTreeMap::new();
    for rel_dir in &trashed_folder_paths {
        let prefix = format!("{rel_dir}/");
        for path in state.files.keys() {
            if path.starts_with(&prefix) {
                remote_events.insert(path.clone(), RemoteFileEvent::Trashed);
            }
        }
    }

    for (rel_path, item) in imported_files {
        let target_rel = resolve_remote_event_path(
            &rel_path,
            &item.id,
            tracked_id_to_path.get(&item.id).map(String::as_str),
            &state.files,
            &remote_events,
        );
        remote_events.insert(target_rel, RemoteFileEvent::Updated(item));
    }

    for item in changes {
        if item.is_folder {
            continue;
        }
        if item.trashed {
            if let Some(old_path) = tracked_id_to_path.get(&item.id) {
                remote_events.insert(old_path.clone(), RemoteFileEvent::Trashed);
            }
            continue;
        }

        let parent_rel = item
            .parent_id
            .as_deref()
            .and_then(|pid| folder_id_to_path.get(pid));

        match parent_rel {
            Some(parent_dir) => {
                if !is_valid_note_name(&item.name) {
                    if let Some(old_path) = tracked_id_to_path.get(&item.id) {
                        remote_events.insert(old_path.clone(), RemoteFileEvent::Trashed);
                    }
                    continue;
                }
                let raw_rel = join_rel_path(parent_dir, &item.name);
                let old_path_opt = tracked_id_to_path.get(&item.id).cloned();
                let new_rel = resolve_remote_event_path(
                    &raw_rel,
                    &item.id,
                    old_path_opt.as_deref(),
                    &state.files,
                    &remote_events,
                );
                if let Some(old_path) = old_path_opt
                    && old_path != new_rel
                {
                    check_cancelled(cancel)?;
                    // Remote file was renamed or moved within the synced subtree.
                    if let Some(old_entry) = state.files.get(&old_path).cloned() {
                        let _lock = acquire_write_lock(mirror_dir, vault_lock_root)?;
                        if let Some(cur) = read_local_file_confined(mirror_dir, &old_path)? {
                            if cur.sha256 == old_entry.local_sha256 {
                                confined_remove_file(mirror_dir, &old_path)?;
                                local_files.remove(&old_path);
                            } else {
                                local_files.insert(old_path.clone(), cur);
                            }
                        } else {
                            local_files.remove(&old_path);
                        }
                    }
                    state.files.remove(&old_path);
                    tracked_id_to_path.insert(item.id.clone(), new_rel.clone());
                }
                remote_events.insert(new_rel, RemoteFileEvent::Updated(item));
            }
            None => {
                // Moved outside our root folder or in another folder we don't mirror.
                if let Some(old_path) = tracked_id_to_path.get(&item.id) {
                    remote_events.insert(old_path.clone(), RemoteFileEvent::Trashed);
                }
            }
        }
    }

    let all_paths: BTreeSet<String> = state
        .files
        .keys()
        .chain(local_files.keys())
        .chain(remote_events.keys())
        .cloned()
        .collect();

    for rel_path in all_paths {
        check_cancelled(cancel)?;
        let prev = state.files.get(&rel_path).cloned();
        let local = local_files.get(&rel_path);
        let remote_event = remote_events.get(&rel_path);

        match (prev, local, remote_event) {
            // Previously synced file: deleted locally, unchanged on remote -> trash remote.
            (Some(entry), None, None) => {
                if is_confirmed_local_deletion(mirror_dir, &canonical_mirror, &rel_path)? {
                    api.trash_file(&entry.remote_id)?;
                    state.files.remove(&rel_path);
                    report.deleted_remote += 1;
                }
            }
            // Deleted on both sides -> drop state.
            (Some(_), None, Some(RemoteFileEvent::Trashed)) => {
                state.files.remove(&rel_path);
            }
            // Deleted locally, remote update event -> check whether it is our own upload echo.
            (Some(entry), None, Some(RemoteFileEvent::Updated(item))) => {
                if !remote_metadata_changed(item, &entry) {
                    if is_confirmed_local_deletion(mirror_dir, &canonical_mirror, &rel_path)? {
                        api.trash_file(&entry.remote_id)?;
                        state.files.remove(&rel_path);
                        report.deleted_remote += 1;
                    }
                } else {
                    let bytes = api.download_file(&item.id)?;
                    check_cancelled(cancel)?;
                    let sha = hash_revision(&bytes);
                    apply_remote_pull_or_conflict(
                        api,
                        mirror_dir,
                        vault_lock_root,
                        &folder_id,
                        &mut state,
                        &local_files,
                        &mut report,
                        &rel_path,
                        None,
                        item,
                        &bytes,
                        &sha,
                    )?;
                }
            }
            // Previously synced file: trashed remotely.
            (Some(entry), Some(_local_file), Some(RemoteFileEvent::Trashed)) => {
                let to_push = {
                    let _lock = acquire_write_lock(mirror_dir, vault_lock_root)?;
                    match read_local_file_confined(mirror_dir, &rel_path)? {
                        None => {
                            state.files.remove(&rel_path);
                            None
                        }
                        Some(cur) if cur.sha256 == entry.local_sha256 => {
                            confined_remove_file(mirror_dir, &rel_path)?;
                            state.files.remove(&rel_path);
                            report.deleted_local += 1;
                            None
                        }
                        Some(cur) => Some(cur),
                    }
                };
                if let Some(cur) = to_push {
                    // Remote deleted while local was edited: keep local edit and re-upload.
                    let uploaded = upload_new_local_file(
                        api,
                        &folder_id,
                        &mut state.folders,
                        &rel_path,
                        &cur.bytes,
                    )?;
                    state.files.insert(
                        rel_path,
                        FileSyncState::from_remote(cur.sha256, &uploaded),
                    );
                    report.pushed += 1;
                }
            }
            // Previously synced file: exists locally, no remote change.
            (Some(entry), Some(local_file), None) => {
                if local_file.sha256 != entry.local_sha256 {
                    let updated = update_or_recreate_remote_file(
                        api,
                        &folder_id,
                        &mut state.folders,
                        &entry.remote_id,
                        &rel_path,
                        &local_file.bytes,
                    )?;
                    state.files.insert(
                        rel_path,
                        FileSyncState::from_remote(local_file.sha256.clone(), &updated),
                    );
                    report.pushed += 1;
                }
            }
            // Previously synced file: exists locally, updated event from remote.
            (Some(entry), Some(local_file), Some(RemoteFileEvent::Updated(item))) => {
                let local_changed = local_file.sha256 != entry.local_sha256;
                let metadata_changed = remote_metadata_changed(item, &entry);

                if !metadata_changed && !local_changed {
                    continue;
                }
                if !metadata_changed && local_changed {
                    let updated = update_or_recreate_remote_file(
                        api,
                        &folder_id,
                        &mut state.folders,
                        &entry.remote_id,
                        &rel_path,
                        &local_file.bytes,
                    )?;
                    state.files.insert(
                        rel_path,
                        FileSyncState::from_remote(local_file.sha256.clone(), &updated),
                    );
                    report.pushed += 1;
                    continue;
                }

                let remote_bytes = api.download_file(&item.id)?;
                check_cancelled(cancel)?;
                let remote_sha = hash_revision(&remote_bytes);
                let remote_content_changed = remote_sha != entry.local_sha256;

                match (local_changed, remote_content_changed) {
                    (false, false) => {
                        state
                            .files
                            .insert(rel_path, FileSyncState::from_remote(remote_sha, item));
                    }
                    (true, false) => {
                        let updated = update_or_recreate_remote_file(
                            api,
                            &folder_id,
                            &mut state.folders,
                            &entry.remote_id,
                            &rel_path,
                            &local_file.bytes,
                        )?;
                        state.files.insert(
                            rel_path,
                            FileSyncState::from_remote(local_file.sha256.clone(), &updated),
                        );
                        report.pushed += 1;
                    }
                    (false, true) => {
                        apply_remote_pull_or_conflict(
                            api,
                            mirror_dir,
                            vault_lock_root,
                            &folder_id,
                            &mut state,
                            &local_files,
                            &mut report,
                            &rel_path,
                            Some(&entry.local_sha256),
                            item,
                            &remote_bytes,
                            &remote_sha,
                        )?;
                    }
                    (true, true) if remote_sha == local_file.sha256 => {
                        state
                            .files
                            .insert(rel_path, FileSyncState::from_remote(remote_sha, item));
                    }
                    (true, true) => {
                        apply_remote_pull_or_conflict(
                            api,
                            mirror_dir,
                            vault_lock_root,
                            &folder_id,
                            &mut state,
                            &local_files,
                            &mut report,
                            &rel_path,
                            None,
                            item,
                            &remote_bytes,
                            &remote_sha,
                        )?;
                    }
                }
            }
            // New local-only file.
            (None, Some(local_file), None) | (None, Some(local_file), Some(RemoteFileEvent::Trashed)) => {
                let uploaded = upload_new_local_file(
                    api,
                    &folder_id,
                    &mut state.folders,
                    &rel_path,
                    &local_file.bytes,
                )?;
                state.files.insert(
                    rel_path,
                    FileSyncState::from_remote(local_file.sha256.clone(), &uploaded),
                );
                report.pushed += 1;
            }
            // New remote-only file.
            (None, None, Some(RemoteFileEvent::Updated(item))) => {
                let bytes = api.download_file(&item.id)?;
                check_cancelled(cancel)?;
                let sha = hash_revision(&bytes);
                apply_remote_pull_or_conflict(
                    api,
                    mirror_dir,
                    vault_lock_root,
                    &folder_id,
                    &mut state,
                    &local_files,
                    &mut report,
                    &rel_path,
                    None,
                    item,
                    &bytes,
                    &sha,
                )?;
            }
            // Both created independently without prior state.
            (None, Some(local_file), Some(RemoteFileEvent::Updated(item))) => {
                let remote_bytes = api.download_file(&item.id)?;
                check_cancelled(cancel)?;
                let remote_sha = hash_revision(&remote_bytes);
                if remote_sha == local_file.sha256 {
                    state
                        .files
                        .insert(rel_path, FileSyncState::from_remote(remote_sha, item));
                } else {
                    apply_remote_pull_or_conflict(
                        api,
                        mirror_dir,
                        vault_lock_root,
                        &folder_id,
                        &mut state,
                        &local_files,
                        &mut report,
                        &rel_path,
                        None,
                        item,
                        &remote_bytes,
                        &remote_sha,
                    )?;
                }
            }
            (None, None, None) | (None, None, Some(RemoteFileEvent::Trashed)) => {}
        }
    }

    // Create any new local subdirectories on remote.
    for rel_dir in &local_dirs {
        check_cancelled(cancel)?;
        ensure_remote_folder(api, &folder_id, &mut state.folders, rel_dir)?;
    }

    // Remove empty local directories whose remote folder was trashed.
    if !trashed_folder_paths.is_empty() {
        trashed_folder_paths.sort_by_key(|p| std::cmp::Reverse(p.len()));
        check_cancelled(cancel)?;
        let _lock = acquire_write_lock(mirror_dir, vault_lock_root)?;
        for rel_dir in trashed_folder_paths {
            let _ = confined_remove_dir(mirror_dir, &rel_dir);
        }
    }

    // Trash remote folders that were deleted locally (and have no remaining tracked files).
    let mut removed_local_dirs = Vec::new();
    for rel_dir in state.folders.keys() {
        if !local_dirs.contains(rel_dir)
            && !newly_added_dirs.contains(rel_dir)
            && !has_tracked_descendant(&state.files, rel_dir)
            && is_confirmed_local_deletion(mirror_dir, &canonical_mirror, rel_dir)?
        {
            removed_local_dirs.push(rel_dir.clone());
        }
    }
    let mut removed_sorted = removed_local_dirs;
    removed_sorted.sort_by_key(|p| std::cmp::Reverse(p.len()));
    for rel_dir in removed_sorted {
        check_cancelled(cancel)?;
        if let Some(remote_folder_id) = state.folders.remove(&rel_dir) {
            api.trash_file(&remote_folder_id)?;
        }
    }

    check_cancelled(cancel)?;
    state.start_page_token = Some(next_token);
    save_sync_state(mirror_dir, &state)?;
    Ok(report)
}

type RemoteFolderChanges = (HashMap<String, String>, Vec<(String, String)>, Vec<String>);

#[allow(clippy::too_many_arguments)]
fn apply_remote_folder_changes(
    mirror_dir: &Path,
    vault_lock_root: Option<&Path>,
    root_folder_id: &str,
    state: &mut SyncState,
    local_dirs: &mut BTreeSet<String>,
    local_files: &mut BTreeMap<String, LocalFile>,
    changes: &[RemoteItem],
    cancel: Option<&AtomicBool>,
) -> io::Result<RemoteFolderChanges> {
    let old_id_to_rel: HashMap<String, String> = state
        .folders
        .iter()
        .map(|(rel, id)| (id.clone(), rel.clone()))
        .collect();

    let mut folder_meta: HashMap<String, (String, Option<String>)> = HashMap::new();
    for (rel_dir, id) in &state.folders {
        let (parent_rel, name) = rel_dir.rsplit_once('/').unwrap_or(("", rel_dir));
        let parent_id = if parent_rel.is_empty() {
            Some(root_folder_id.to_string())
        } else {
            state.folders.get(parent_rel).cloned()
        };
        folder_meta.insert(id.clone(), (name.to_string(), parent_id));
    }

    for item in changes {
        if !item.is_folder || item.id == root_folder_id {
            continue;
        }
        if item.trashed {
            folder_meta.remove(&item.id);
        } else {
            folder_meta.insert(item.id.clone(), (item.name.clone(), item.parent_id.clone()));
        }
    }

    let mut new_id_to_rel: HashMap<String, String> = HashMap::new();
    new_id_to_rel.insert(root_folder_id.to_string(), String::new());
    loop {
        let mut progressed = false;
        for (id, (name, parent_id)) in &folder_meta {
            if new_id_to_rel.contains_key(id) {
                continue;
            }
            if !is_safe_segment(name) || name.starts_with('.') {
                continue;
            }
            let Some(pid) = parent_id.as_deref() else {
                continue;
            };
            if let Some(parent_rel) = new_id_to_rel.get(pid).cloned() {
                new_id_to_rel.insert(id.clone(), join_rel_path(&parent_rel, name));
                progressed = true;
            }
        }
        if !progressed {
            break;
        }
    }

    let mut current_id_to_rel = old_id_to_rel.clone();
    let mut moved_ids: Vec<String> = old_id_to_rel
        .iter()
        .filter_map(|(id, old_rel)| {
            new_id_to_rel
                .get(id)
                .filter(|new_rel| *new_rel != old_rel)
                .map(|_| id.clone())
        })
        .collect();
    moved_ids.sort_by_key(|id| new_id_to_rel[id].split('/').count());

    let mut staging_seq = 0usize;
    for id in moved_ids {
        check_cancelled(cancel)?;
        let Some(cur_rel) = current_id_to_rel.get(&id).cloned() else {
            continue;
        };
        let target_rel = new_id_to_rel[&id].clone();
        if cur_rel == target_rel {
            continue;
        }

        // If another tracked folder that also needs to move currently occupies `target_rel`,
        // stage it temporarily inside `canonical_mirror` to break swaps cleanly.
        if let Some(occupant_id) = current_id_to_rel
            .iter()
            .find_map(|(other_id, other_rel)| {
                (other_id != &id && other_rel == &target_rel).then(|| other_id.clone())
            })
        {
            let staging_name = loop {
                let candidate = format!(".drive-sync-move-{staging_seq}");
                staging_seq += 1;
                match fs::symlink_metadata(mirror_dir.join(&candidate)) {
                    Ok(_) => continue,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => break candidate,
                    Err(e) => return Err(e),
                }
            };
            {
                let _lock = acquire_write_lock(mirror_dir, vault_lock_root)?;
                confined_move_dir_allow_staging(mirror_dir, &target_rel, &staging_name)?;
            }
            rewrite_moved_folder_keys(
                &target_rel,
                &staging_name,
                state,
                local_dirs,
                local_files,
                &mut current_id_to_rel,
            );
            current_id_to_rel.insert(occupant_id, staging_name);
            // Checkpoint immediately so an interrupted swap can resume from the staged path.
            save_sync_state(mirror_dir, state)?;
        }

        {
            let _lock = acquire_write_lock(mirror_dir, vault_lock_root)?;
            confined_move_dir_allow_staging(mirror_dir, &cur_rel, &target_rel)?;
        }
        rewrite_moved_folder_keys(
            &cur_rel,
            &target_rel,
            state,
            local_dirs,
            local_files,
            &mut current_id_to_rel,
        );
        current_id_to_rel.insert(id, target_rel);
        // Checkpoint after each move while keeping the prior `start_page_token` until sync finishes.
        save_sync_state(mirror_dir, state)?;
    }

    let mut newly_added_pairs: Vec<(String, String)> = new_id_to_rel
        .iter()
        .filter(|(id, _)| id.as_str() != root_folder_id && !old_id_to_rel.contains_key(*id))
        .map(|(id, rel)| (id.clone(), rel.clone()))
        .collect();
    newly_added_pairs.sort_by_key(|(_, rel)| rel.split('/').count());

    let mut newly_added_out = Vec::new();
    if !newly_added_pairs.is_empty() {
        check_cancelled(cancel)?;
        let _lock = acquire_write_lock(mirror_dir, vault_lock_root)?;
        for (id, rel_dir) in newly_added_pairs {
            check_cancelled(cancel)?;
            ensure_confined_dir(mirror_dir, &rel_dir)?;
            state.folders.insert(rel_dir.clone(), id.clone());
            newly_added_out.push((id, rel_dir));
        }
    }

    let existing_folders: Vec<(String, String)> = state
        .folders
        .iter()
        .map(|(rel, id)| (rel.clone(), id.clone()))
        .collect();
    let mut trashed_folder_paths = Vec::new();
    for (rel_dir, id) in existing_folders {
        if !new_id_to_rel.contains_key(&id) {
            state.folders.remove(&rel_dir);
            trashed_folder_paths.push(rel_dir);
        }
    }

    Ok((new_id_to_rel, newly_added_out, trashed_folder_paths))
}

fn rewrite_moved_folder_keys(
    old_prefix: &str,
    new_prefix: &str,
    state: &mut SyncState,
    local_dirs: &mut BTreeSet<String>,
    local_files: &mut BTreeMap<String, LocalFile>,
    current_id_to_rel: &mut HashMap<String, String>,
) {
    let rewrite = |path: &str| -> Option<String> {
        if path == old_prefix {
            Some(new_prefix.to_string())
        } else {
            path.strip_prefix(old_prefix)
                .and_then(|rest| rest.strip_prefix('/'))
                .map(|rest| format!("{new_prefix}/{rest}"))
        }
    };

    let old_folders = std::mem::take(&mut state.folders);
    for (k, v) in old_folders {
        let new_k = rewrite(&k).unwrap_or(k);
        state.folders.insert(new_k, v);
    }

    let old_files = std::mem::take(&mut state.files);
    for (k, v) in old_files {
        let new_k = rewrite(&k).unwrap_or(k);
        state.files.insert(new_k, v);
    }

    let old_dirs = std::mem::take(local_dirs);
    for d in old_dirs {
        let new_d = rewrite(&d).unwrap_or(d);
        local_dirs.insert(new_d);
    }

    let old_local_files = std::mem::take(local_files);
    for (k, v) in old_local_files {
        let new_k = rewrite(&k).unwrap_or(k);
        local_files.insert(new_k, v);
    }

    for rel in current_id_to_rel.values_mut() {
        if let Some(updated) = rewrite(rel) {
            *rel = updated;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_remote_pull_or_conflict(
    api: &dyn DriveApi,
    mirror_dir: &Path,
    vault_lock_root: Option<&Path>,
    root_folder_id: &str,
    state: &mut SyncState,
    local_files: &BTreeMap<String, LocalFile>,
    report: &mut DriveSyncReport,
    rel_path: &str,
    expected_unchanged_sha: Option<&str>,
    remote_item: &RemoteItem,
    remote_bytes: &[u8],
    remote_sha: &str,
) -> io::Result<()> {
    let conflict_to_upload: Option<(String, LocalFile)> = {
        let _lock = acquire_write_lock(mirror_dir, vault_lock_root)?;
        let current = read_local_file_confined(mirror_dir, rel_path)?;
        match current {
            Some(cur) if cur.sha256 == remote_sha => {
                state.files.insert(
                    rel_path.to_string(),
                    FileSyncState::from_remote(remote_sha.to_string(), remote_item),
                );
                None
            }
            Some(cur) if expected_unchanged_sha.is_some_and(|exp| cur.sha256 == exp) => {
                confined_atomic_write(mirror_dir, rel_path, remote_bytes)?;
                state.files.insert(
                    rel_path.to_string(),
                    FileSyncState::from_remote(remote_sha.to_string(), remote_item),
                );
                report.pulled += 1;
                None
            }
            Some(cur) => {
                let conflict_rel =
                    next_conflict_path(rel_path, local_files, &state.files, mirror_dir)?;
                confined_atomic_write(mirror_dir, &conflict_rel, &cur.bytes)?;
                confined_atomic_write(mirror_dir, rel_path, remote_bytes)?;
                Some((conflict_rel, cur))
            }
            None => {
                confined_atomic_write(mirror_dir, rel_path, remote_bytes)?;
                state.files.insert(
                    rel_path.to_string(),
                    FileSyncState::from_remote(remote_sha.to_string(), remote_item),
                );
                report.pulled += 1;
                None
            }
        }
    };

    if let Some((conflict_rel, cur)) = conflict_to_upload {
        let uploaded_conflict = upload_new_local_file(
            api,
            root_folder_id,
            &mut state.folders,
            &conflict_rel,
            &cur.bytes,
        )?;
        state.files.insert(
            rel_path.to_string(),
            FileSyncState::from_remote(remote_sha.to_string(), remote_item),
        );
        state.files.insert(
            conflict_rel,
            FileSyncState::from_remote(cur.sha256, &uploaded_conflict),
        );
        report.conflicts += 1;
    }
    Ok(())
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn next_conflict_path(
    rel_path: &str,
    local_files: &BTreeMap<String, LocalFile>,
    state_files: &BTreeMap<String, FileSyncState>,
    mirror_dir: &Path,
) -> io::Result<String> {
    let (dir, filename) = match rel_path.rsplit_once('/') {
        Some((d, f)) => (d, f),
        None => ("", rel_path),
    };
    let path = Path::new(filename);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(filename);
    let ext = path.extension().and_then(|e| e.to_str());
    let ext_part = ext.map(|e| format!(".{e}")).unwrap_or_default();

    for idx in 1..=MAX_CONFLICT_ATTEMPTS {
        let suffix = if idx == 1 {
            " (conflict)".to_string()
        } else {
            format!(" (conflict {idx})")
        };
        let max_stem_bytes = MAX_CONFLICT_FILENAME_BYTES.saturating_sub(suffix.len() + ext_part.len());
        let truncated_stem = truncate_utf8(stem, max_stem_bytes);
        let candidate_name = format!("{truncated_stem}{suffix}{ext_part}");
        let candidate_rel = join_rel_path(dir, &candidate_name);
        let candidate_key = rel_path_equiv_key(&candidate_rel);
        if local_files
            .keys()
            .any(|k| rel_path_equiv_key(k) == candidate_key)
            || state_files
                .keys()
                .any(|k| rel_path_equiv_key(k) == candidate_key)
        {
            continue;
        }
        match fs::symlink_metadata(mirror_dir.join(&candidate_rel)) {
            Ok(_) => continue,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(candidate_rel),
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("Exhausted conflict filename attempts for {rel_path:?}"),
    ))
}

fn remote_metadata_changed(item: &RemoteItem, entry: &FileSyncState) -> bool {
    match (&item.md5_checksum, &entry.remote_md5) {
        (Some(new_md5), Some(old_md5)) => new_md5 != old_md5,
        _ => match (&item.modified_time, &entry.remote_modified_time) {
            (Some(new_ts), Some(old_ts)) => new_ts != old_ts,
            _ => true,
        },
    }
}

fn disambiguate_remote_rel_path<F>(rel_path: &str, remote_id: &str, mut is_taken: F) -> String
where
    F: FnMut(&str) -> bool,
{
    let (parent, file_name) = match rel_path.rsplit_once('/') {
        Some((p, n)) => (p, n),
        None => ("", rel_path),
    };
    let (stem, ext) = match file_name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, format!(".{e}")),
        _ => (file_name, String::new()),
    };
    let clean_id: String = remote_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(8)
        .collect();
    let short_id = if clean_id.is_empty() {
        "dup".to_string()
    } else {
        clean_id
    };

    for attempt in 1..=MAX_CONFLICT_ATTEMPTS {
        let suffix = if attempt == 1 {
            format!(" ({short_id})")
        } else {
            format!(" ({short_id} {attempt})")
        };
        let max_stem = MAX_CONFLICT_FILENAME_BYTES.saturating_sub(suffix.len() + ext.len());
        let mut trunc_end = stem.len().min(max_stem);
        while trunc_end > 0 && !stem.is_char_boundary(trunc_end) {
            trunc_end -= 1;
        }
        let truncated_stem = stem[..trunc_end].trim_end_matches([' ', '.']);
        let safe_stem = if truncated_stem.is_empty() {
            "note"
        } else {
            truncated_stem
        };
        let candidate_name = format!("{safe_stem}{suffix}{ext}");
        let candidate_rel = join_rel_path(parent, &candidate_name);
        if !is_taken(&candidate_rel) {
            return candidate_rel;
        }
    }
    join_rel_path(parent, &format!("note ({short_id}){ext}"))
}

fn rel_path_equiv_key(rel_path: &str) -> String {
    rel_path.to_uppercase()
}

fn resolve_remote_event_path(
    raw_rel: &str,
    remote_id: &str,
    existing_path: Option<&str>,
    tracked_files: &BTreeMap<String, FileSyncState>,
    remote_events: &BTreeMap<String, RemoteFileEvent>,
) -> String {
    let is_taken_by_other = |candidate: &str| {
        let candidate_key = rel_path_equiv_key(candidate);
        tracked_files.iter().any(|(path, entry)| {
            entry.remote_id != remote_id && rel_path_equiv_key(path) == candidate_key
        }) || remote_events.iter().any(|(path, ev)| {
            matches!(ev, RemoteFileEvent::Updated(other) if other.id != remote_id)
                && rel_path_equiv_key(path) == candidate_key
        })
    };

    if !is_taken_by_other(raw_rel) {
        return raw_rel.to_string();
    }

    if let Some(old_path) = existing_path {
        let old_parent = old_path.rsplit_once('/').map_or("", |(p, _)| p);
        let new_parent = raw_rel.rsplit_once('/').map_or("", |(p, _)| p);
        if rel_path_equiv_key(old_parent) == rel_path_equiv_key(new_parent)
            && !is_taken_by_other(old_path)
        {
            return old_path.to_string();
        }
    }

    disambiguate_remote_rel_path(raw_rel, remote_id, is_taken_by_other)
}

fn collect_remote_tree(
    api: &dyn DriveApi,
    folder_id: &str,
    prefix: &str,
    folders: &mut BTreeMap<String, String>,
    files: &mut BTreeMap<String, RemoteItem>,
    cancel: Option<&AtomicBool>,
) -> io::Result<()> {
    check_cancelled(cancel)?;
    let mut children = api.list_children(folder_id)?;
    children.sort_by(|a, b| {
        a.modified_time
            .as_deref()
            .unwrap_or("")
            .cmp(b.modified_time.as_deref().unwrap_or(""))
            .then_with(|| a.id.cmp(&b.id))
    });
    for item in children {
        check_cancelled(cancel)?;
        if item.trashed || item.name.starts_with('.') || !is_safe_segment(&item.name) {
            continue;
        }
        let rel = join_rel_path(prefix, &item.name);
        if item.is_folder {
            let child_id = item.id.clone();
            folders.insert(rel.clone(), child_id.clone());
            collect_remote_tree(api, &child_id, &rel, folders, files, cancel)?;
        } else if is_valid_note_name(&item.name) {
            let is_taken_by_other = |candidate: &str| {
                let candidate_key = rel_path_equiv_key(candidate);
                files.iter().any(|(existing, other)| {
                    other.id != item.id && rel_path_equiv_key(existing) == candidate_key
                })
            };
            let target_rel = if is_taken_by_other(&rel) {
                disambiguate_remote_rel_path(&rel, &item.id, is_taken_by_other)
            } else {
                rel
            };
            files.insert(target_rel, item);
        }
    }
    Ok(())
}

fn scan_local_mirror(
    root: &Path,
    canonical_root: &Path,
    prefix: &str,
    tracked_staging_dirs: &BTreeSet<String>,
    dirs: &mut BTreeSet<String>,
    files: &mut BTreeMap<String, LocalFile>,
    cancel: Option<&AtomicBool>,
) -> io::Result<()> {
    check_cancelled(cancel)?;
    let is_root = prefix.is_empty();
    let current = if is_root {
        root.to_path_buf()
    } else {
        root.join(prefix)
    };
    let current_meta = match fs::symlink_metadata(&current) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound && !is_root => return Ok(()),
        Err(err) => return Err(err),
    };
    if current_meta.file_type().is_symlink()
        || is_link(&current, &current_meta)
        || !current_meta.is_dir()
    {
        if is_root {
            return Err(invalid_mirror_path(format!(
                "Google Drive mirror root is no longer a valid directory: {}",
                root.display()
            )));
        }
        return Ok(());
    }
    let canonical_current = current.canonicalize()?;
    if is_root {
        if canonical_current != canonical_root {
            return Err(invalid_mirror_path(format!(
                "Google Drive mirror root changed during sync: {}",
                root.display()
            )));
        }
    } else if !canonical_current.starts_with(canonical_root) {
        return Ok(());
    }
    let entries = match fs::read_dir(&canonical_current) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound && !is_root => return Ok(()),
        Err(err) => return Err(err),
    };

    for entry in entries {
        check_cancelled(cancel)?;
        let entry = entry?;
        let name_os = entry.file_name();
        let Some(name) = name_os.to_str() else {
            continue;
        };
        let is_tracked_staging =
            is_root && name.starts_with(".drive-sync-move-") && tracked_staging_dirs.contains(name);
        if !is_tracked_staging && (name.starts_with('.') || !is_safe_segment(name)) {
            continue;
        }

        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() || is_link(&path, &meta) {
            continue;
        }

        let rel = join_rel_path(prefix, name);
        if meta.is_dir() {
            dirs.insert(rel.clone());
            scan_local_mirror(
                root,
                canonical_root,
                &rel,
                tracked_staging_dirs,
                dirs,
                files,
                cancel,
            )?;
        } else if meta.is_file() && is_valid_note_name(name) {
            let bytes = fs::read(&path)?;
            let sha256 = hash_revision(&bytes);
            files.insert(rel, LocalFile { bytes, sha256 });
        }
    }
    Ok(())
}

fn upload_new_local_file(
    api: &dyn DriveApi,
    root_folder_id: &str,
    folders: &mut BTreeMap<String, String>,
    rel_path: &str,
    content: &[u8],
) -> io::Result<RemoteItem> {
    let (parent_rel, file_name) = match rel_path.rsplit_once('/') {
        Some((dir, name)) => (dir, name),
        None => ("", rel_path),
    };
    let parent_id = ensure_remote_folder(api, root_folder_id, folders, parent_rel)?;
    api.create_file(&parent_id, file_name, content)
}

fn update_or_recreate_remote_file(
    api: &dyn DriveApi,
    root_folder_id: &str,
    folders: &mut BTreeMap<String, String>,
    remote_id: &str,
    rel_path: &str,
    content: &[u8],
) -> io::Result<RemoteItem> {
    match api.update_file(remote_id, content) {
        Ok(item) => Ok(item),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            upload_new_local_file(api, root_folder_id, folders, rel_path, content)
        }
        Err(err) => Err(err),
    }
}

fn ensure_remote_folder(
    api: &dyn DriveApi,
    root_folder_id: &str,
    folders: &mut BTreeMap<String, String>,
    rel_dir: &str,
) -> io::Result<String> {
    if rel_dir.is_empty() {
        return Ok(root_folder_id.to_string());
    }
    if let Some(id) = folders.get(rel_dir) {
        return Ok(id.clone());
    }

    let mut parent_id = root_folder_id.to_string();
    let mut accumulated = String::new();
    for segment in rel_dir.split('/').filter(|s| !s.is_empty()) {
        accumulated = join_rel_path(&accumulated, segment);
        if let Some(existing_id) = folders.get(&accumulated) {
            parent_id = existing_id.clone();
        } else {
            let created = api.create_folder(&parent_id, segment)?;
            parent_id = created.id.clone();
            folders.insert(accumulated.clone(), created.id);
        }
    }
    Ok(parent_id)
}

fn has_tracked_descendant(files: &BTreeMap<String, FileSyncState>, rel_dir: &str) -> bool {
    let prefix = format!("{rel_dir}/");
    files.keys().any(|path| path.starts_with(&prefix))
}

fn check_cancelled(cancel: Option<&AtomicBool>) -> io::Result<()> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "Sync cancelled."));
    }
    Ok(())
}

fn lock_drive_sync(canonical_mirror: &Path) -> io::Result<fs::File> {
    let lock_path = canonical_mirror.join(SYNC_LOCK_FILE_NAME);
    if fs::symlink_metadata(&lock_path)
        .is_ok_and(|meta| !meta.is_file() || is_link(&lock_path, &meta))
    {
        return Err(invalid_mirror_path(format!(
            "Invalid Drive sync lock at {}",
            lock_path.display()
        )));
    }
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000).share_mode(0x3);
    }
    let file = options.open(&lock_path)?;
    file.lock()?;
    Ok(file)
}

fn acquire_write_lock(
    mirror_dir: &Path,
    vault_lock_root: Option<&Path>,
) -> io::Result<(fs::File, Option<fs::File>)> {
    let canonical_mirror = verify_mirror_dir(mirror_dir)?;
    let Some(vault_root) = vault_lock_root else {
        return Ok((lock_vault_writes(&canonical_mirror)?, None));
    };
    let canonical_vault = vault_root.canonicalize()?;
    if canonical_vault == canonical_mirror {
        return Ok((lock_vault_writes(&canonical_mirror)?, None));
    }
    let (lo, hi) = if canonical_mirror <= canonical_vault {
        (canonical_mirror, canonical_vault)
    } else {
        (canonical_vault, canonical_mirror)
    };
    Ok((lock_vault_writes(&lo)?, Some(lock_vault_writes(&hi)?)))
}

fn invalid_mirror_path(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

fn verify_not_link_dir(path: &Path, msg: &str) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || is_link(path, &meta) {
        return Err(invalid_mirror_path(msg));
    }
    if !meta.is_dir() {
        return Err(invalid_mirror_path(format!(
            "Expected a directory at {}",
            path.display()
        )));
    }
    Ok(())
}

fn ensure_mirror_dir(mirror_dir: &Path) -> io::Result<PathBuf> {
    match fs::symlink_metadata(mirror_dir) {
        Ok(_) => verify_mirror_dir(mirror_dir),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let abs = std::path::absolute(mirror_dir)?;
            let mut missing = Vec::new();
            let mut cursor = abs.as_path();
            loop {
                match fs::symlink_metadata(cursor) {
                    Ok(_) => {
                        verify_not_link_dir(
                            cursor,
                            "Drive mirror ancestor cannot be a symlink or junction.",
                        )?;
                        break;
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        let Some(name) = cursor.file_name() else {
                            return Err(e);
                        };
                        missing.push(name.to_os_string());
                        cursor = cursor.parent().ok_or(e)?;
                    }
                    Err(e) => return Err(e),
                }
            }
            let mut cur = cursor.to_path_buf();
            for component in missing.into_iter().rev() {
                cur.push(component);
                match fs::create_dir(&cur) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e),
                }
                verify_not_link_dir(&cur, "Drive mirror directory cannot be a symlink or junction.")?;
            }
            verify_mirror_dir(mirror_dir)
        }
        Err(err) => Err(err),
    }
}

fn verify_mirror_dir(mirror_dir: &Path) -> io::Result<PathBuf> {
    verify_not_link_dir(
        mirror_dir,
        "Drive mirror directory cannot be a symlink or junction.",
    )?;
    mirror_dir.canonicalize()
}

fn verify_state_file_not_link(state_path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(state_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || is_link(state_path, &meta) || !meta.is_file() {
                return Err(invalid_mirror_path(
                    "Drive sync state file cannot be a symlink, junction, or directory.",
                ));
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn validate_rel_path(rel: &str, allow_empty: bool) -> io::Result<()> {
    if rel.is_empty() {
        return if allow_empty {
            Ok(())
        } else {
            Err(invalid_mirror_path("Empty relative mirror path."))
        };
    }
    if rel.contains('\\') {
        return Err(invalid_mirror_path(format!(
            "Invalid relative mirror path: {rel:?}"
        )));
    }
    for segment in rel.split('/') {
        if !is_safe_segment(segment) {
            return Err(invalid_mirror_path(format!(
                "Unsafe relative mirror segment: {segment:?}"
            )));
        }
    }
    Ok(())
}

fn is_internal_staging_dir(rel: &str) -> bool {
    rel.starts_with(".drive-sync-move-")
        && !rel.contains(['/', '\\', '\0'])
        && rel != "."
        && rel != ".."
}

fn ensure_confined_dir(mirror_dir: &Path, rel_dir: &str) -> io::Result<PathBuf> {
    validate_rel_path(rel_dir, true)?;
    let canonical_mirror = verify_mirror_dir(mirror_dir)?;
    if rel_dir.is_empty() {
        return Ok(canonical_mirror);
    }

    let mut cur = mirror_dir.to_path_buf();
    for segment in rel_dir.split('/') {
        cur.push(segment);
        match fs::symlink_metadata(&cur) {
            Ok(_) => {
                verify_not_link_dir(&cur, "Symlinks and junctions are not allowed inside the Drive mirror.")?;
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                match fs::create_dir(&cur) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e),
                }
                verify_not_link_dir(
                    &cur,
                    "Symlinks and junctions are not allowed inside the Drive mirror.",
                )?;
            }
            Err(err) => return Err(err),
        }
        let canonical_cur = cur.canonicalize()?;
        if canonical_cur == canonical_mirror || !canonical_cur.starts_with(&canonical_mirror) {
            return Err(invalid_mirror_path("Path escapes the Drive mirror directory."));
        }
    }
    cur.canonicalize()
}

fn resolve_confined_existing_dir(
    mirror_dir: &Path,
    rel_dir: &str,
    allow_staging: bool,
) -> io::Result<Option<PathBuf>> {
    if allow_staging && is_internal_staging_dir(rel_dir) {
        let canonical_mirror = verify_mirror_dir(mirror_dir)?;
        let cur = mirror_dir.join(rel_dir);
        match fs::symlink_metadata(&cur) {
            Ok(_) => {
                verify_not_link_dir(&cur, "Symlinks and junctions are not allowed inside the Drive mirror.")?;
                let canonical = cur.canonicalize()?;
                if canonical == canonical_mirror || !canonical.starts_with(&canonical_mirror) {
                    return Err(invalid_mirror_path("Path escapes the Drive mirror directory."));
                }
                return Ok(Some(canonical));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        }
    }

    validate_rel_path(rel_dir, true)?;
    let canonical_mirror = verify_mirror_dir(mirror_dir)?;
    if rel_dir.is_empty() {
        return Ok(Some(canonical_mirror));
    }

    let mut cur = mirror_dir.to_path_buf();
    for segment in rel_dir.split('/') {
        cur.push(segment);
        match fs::symlink_metadata(&cur) {
            Ok(_) => {
                verify_not_link_dir(&cur, "Symlinks and junctions are not allowed inside the Drive mirror.")?;
                let canonical = cur.canonicalize()?;
                if canonical == canonical_mirror || !canonical.starts_with(&canonical_mirror) {
                    return Err(invalid_mirror_path("Path escapes the Drive mirror directory."));
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        }
    }
    Ok(Some(cur.canonicalize()?))
}

fn read_local_file_confined(mirror_dir: &Path, rel_path: &str) -> io::Result<Option<LocalFile>> {
    validate_rel_path(rel_path, false)?;
    let canonical_mirror = verify_mirror_dir(mirror_dir)?;
    let (parent_rel, leaf_name) = rel_path.rsplit_once('/').unwrap_or(("", rel_path));
    let Some(canonical_parent) = resolve_confined_existing_dir(mirror_dir, parent_rel, false)? else {
        return Ok(None);
    };
    let leaf = canonical_parent.join(leaf_name);
    let meta = match fs::symlink_metadata(&leaf) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    if meta.file_type().is_symlink() || is_link(&leaf, &meta) || !meta.is_file() {
        return Err(invalid_mirror_path(
            "Target note inside Drive mirror cannot be a symlink, junction, or directory.",
        ));
    }
    let canonical_leaf = leaf.canonicalize()?;
    if canonical_leaf == canonical_mirror || !canonical_leaf.starts_with(&canonical_mirror) {
        return Err(invalid_mirror_path("Path escapes the Drive mirror directory."));
    }
    let bytes = fs::read(&canonical_leaf)?;
    let sha256 = hash_revision(&bytes);
    Ok(Some(LocalFile { bytes, sha256 }))
}

fn confined_atomic_write(mirror_dir: &Path, rel_path: &str, bytes: &[u8]) -> io::Result<()> {
    validate_rel_path(rel_path, false)?;
    let canonical_mirror = verify_mirror_dir(mirror_dir)?;
    let (parent_rel, leaf_name) = rel_path.rsplit_once('/').unwrap_or(("", rel_path));
    let canonical_parent = ensure_confined_dir(mirror_dir, parent_rel)?;
    if parent_rel.is_empty() {
        if canonical_parent != canonical_mirror {
            return Err(invalid_mirror_path("Path escapes the Drive mirror directory."));
        }
    } else if canonical_parent == canonical_mirror || !canonical_parent.starts_with(&canonical_mirror) {
        return Err(invalid_mirror_path("Path escapes the Drive mirror directory."));
    }

    let dest = canonical_parent.join(leaf_name);
    if let Ok(meta) = fs::symlink_metadata(&dest)
        && (meta.file_type().is_symlink() || is_link(&dest, &meta) || meta.is_dir())
    {
        return Err(invalid_mirror_path(
            "Destination inside Drive mirror cannot be a symlink, junction, or directory.",
        ));
    }

    let mut temp = tempfile::Builder::new()
        .prefix(".drive-sync-")
        .suffix(".tmp")
        .tempfile_in(&canonical_parent)?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;

    // Re-verify confinement right before persisting.
    let rechecked_parent = ensure_confined_dir(mirror_dir, parent_rel)?;
    if rechecked_parent != canonical_parent {
        return Err(invalid_mirror_path(
            "Drive mirror parent changed while writing.",
        ));
    }
    if let Ok(meta) = fs::symlink_metadata(&dest)
        && (meta.file_type().is_symlink() || is_link(&dest, &meta) || meta.is_dir())
    {
        return Err(invalid_mirror_path(
            "Destination inside Drive mirror became a symlink, junction, or directory.",
        ));
    }
    temp.persist(&dest).map_err(|err| err.error)?;
    Ok(())
}

fn confined_remove_file(mirror_dir: &Path, rel_path: &str) -> io::Result<()> {
    validate_rel_path(rel_path, false)?;
    let canonical_mirror = verify_mirror_dir(mirror_dir)?;
    let (parent_rel, leaf_name) = rel_path.rsplit_once('/').unwrap_or(("", rel_path));
    let Some(canonical_parent) = resolve_confined_existing_dir(mirror_dir, parent_rel, false)? else {
        return Ok(());
    };
    let leaf = canonical_parent.join(leaf_name);
    match fs::symlink_metadata(&leaf) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || is_link(&leaf, &meta) || !meta.is_file() {
                return Err(invalid_mirror_path(
                    "Cannot delete symlink, junction, or directory via file deletion.",
                ));
            }
            let canonical_leaf = leaf.canonicalize()?;
            if canonical_leaf == canonical_mirror || !canonical_leaf.starts_with(&canonical_mirror) {
                return Err(invalid_mirror_path("Path escapes the Drive mirror directory."));
            }
            fs::remove_file(&canonical_leaf)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn confined_remove_dir(mirror_dir: &Path, rel_dir: &str) -> io::Result<()> {
    validate_rel_path(rel_dir, false)?;
    let canonical_mirror = verify_mirror_dir(mirror_dir)?;
    let Some(canonical_dir) = resolve_confined_existing_dir(mirror_dir, rel_dir, false)? else {
        return Ok(());
    };
    if canonical_dir == canonical_mirror || !canonical_dir.starts_with(&canonical_mirror) {
        return Err(invalid_mirror_path("Path escapes the Drive mirror directory."));
    }
    fs::remove_dir(&canonical_dir)
}

fn confined_move_dir_allow_staging(
    mirror_dir: &Path,
    old_rel: &str,
    new_rel: &str,
) -> io::Result<bool> {
    if !is_internal_staging_dir(old_rel) {
        validate_rel_path(old_rel, false)?;
    }
    if !is_internal_staging_dir(new_rel) {
        validate_rel_path(new_rel, false)?;
    }
    if old_rel == new_rel {
        return Ok(true);
    }

    let canonical_mirror = verify_mirror_dir(mirror_dir)?;
    let Some(canonical_old) = resolve_confined_existing_dir(mirror_dir, old_rel, true)? else {
        return Ok(false);
    };
    if canonical_old == canonical_mirror || !canonical_old.starts_with(&canonical_mirror) {
        return Err(invalid_mirror_path("Source folder escapes the Drive mirror directory."));
    }

    let (canonical_new_parent, new_leaf) = if is_internal_staging_dir(new_rel) {
        (canonical_mirror.clone(), new_rel)
    } else {
        let (new_parent_rel, new_leaf) = new_rel.rsplit_once('/').unwrap_or(("", new_rel));
        let parent = ensure_confined_dir(mirror_dir, new_parent_rel)?;
        (parent, new_leaf)
    };

    let target = canonical_new_parent.join(new_leaf);
    if let Ok(meta) = fs::symlink_metadata(&target)
        && (meta.file_type().is_symlink() || is_link(&target, &meta) || !meta.is_dir())
    {
        return Err(invalid_mirror_path(
            "Target folder inside Drive mirror cannot be a symlink, junction, or file.",
        ));
    }

    match fs::rename(&canonical_old, &target) {
        Ok(()) => Ok(true),
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::AlreadyExists
                    | io::ErrorKind::DirectoryNotEmpty
                    | io::ErrorKind::PermissionDenied
            ) && target.is_dir()
                && !old_rel.eq_ignore_ascii_case(new_rel) =>
        {
            merge_confined_dirs(&canonical_mirror, &canonical_old, &target)?;
            Ok(true)
        }
        Err(err) => Err(err),
    }
}

fn merge_confined_dirs(canonical_mirror: &Path, src: &Path, dst: &Path) -> io::Result<()> {
    verify_not_link_dir(src, "Symlinks and junctions are not allowed inside the Drive mirror.")?;
    verify_not_link_dir(dst, "Symlinks and junctions are not allowed inside the Drive mirror.")?;
    let canonical_src = src.canonicalize()?;
    let canonical_dst = dst.canonicalize()?;
    if !canonical_src.starts_with(canonical_mirror)
        || !canonical_dst.starts_with(canonical_mirror)
    {
        return Err(invalid_mirror_path("Path escapes the Drive mirror directory."));
    }

    for entry in fs::read_dir(&canonical_src)? {
        let entry = entry?;
        let src_child = entry.path();
        let meta = fs::symlink_metadata(&src_child)?;
        if meta.file_type().is_symlink() || is_link(&src_child, &meta) {
            return Err(invalid_mirror_path(
                "Symlinks and junctions are not allowed inside the Drive mirror.",
            ));
        }
        let dst_child = canonical_dst.join(entry.file_name());
        if let Ok(dst_meta) = fs::symlink_metadata(&dst_child) {
            if dst_meta.file_type().is_symlink() || is_link(&dst_child, &dst_meta) {
                return Err(invalid_mirror_path(
                    "Symlinks and junctions are not allowed inside the Drive mirror.",
                ));
            }
            if meta.is_dir() && dst_meta.is_dir() {
                merge_confined_dirs(canonical_mirror, &src_child, &dst_child)?;
            }
        } else {
            fs::rename(&src_child, &dst_child)?;
        }
    }
    let _ = fs::remove_dir(&canonical_src);
    Ok(())
}

fn load_sync_state(path: &Path) -> io::Result<SyncState> {
    verify_state_file_not_link(path)?;
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Failed to parse {STATE_FILE_NAME}: {err}"),
            )
        }),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(SyncState::default()),
        Err(err) => Err(err),
    }
}

fn save_sync_state(mirror_dir: &Path, state: &SyncState) -> io::Result<()> {
    let canonical_mirror = verify_mirror_dir(mirror_dir)?;
    let state_path = canonical_mirror.join(STATE_FILE_NAME);
    verify_state_file_not_link(&state_path)?;
    let mut json = serde_json::to_vec_pretty(state)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    json.push(b'\n');

    let mut temp = tempfile::Builder::new()
        .prefix(".drive-sync-")
        .suffix(".tmp")
        .tempfile_in(&canonical_mirror)?;
    temp.write_all(&json)?;
    temp.as_file().sync_all()?;
    verify_state_file_not_link(&state_path)?;
    temp.persist(&state_path).map_err(|err| err.error)?;
    Ok(())
}

fn join_rel_path(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}/{name}")
    }
}

fn is_valid_note_name(name: &str) -> bool {
    if name.starts_with('.') || !is_safe_segment(name) {
        return false;
    }
    matches!(
        Path::new(name)
            .extension()
            .and_then(|ext| ext.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("md" | "txt")
    )
}

fn is_confirmed_local_deletion(
    mirror_dir: &Path,
    canonical_mirror: &Path,
    rel_path: &str,
) -> io::Result<bool> {
    let current_canonical = verify_mirror_dir(mirror_dir)?;
    if current_canonical != canonical_mirror {
        return Err(invalid_mirror_path(format!(
            "Google Drive mirror root changed during sync: {}",
            mirror_dir.display()
        )));
    }
    Ok(matches!(
        fs::symlink_metadata(mirror_dir.join(rel_path)),
        Err(err) if err.kind() == io::ErrorKind::NotFound
    ))
}

fn is_safe_segment(name: &str) -> bool {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.starts_with('.')
        || name.ends_with(['.', ' '])
        || name.contains(['/', '\\', '\0', ':', '<', '>', '"', '|', '?', '*'])
        || name.chars().any(char::is_control)
    {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    let is_device = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(prefix).is_some_and(|rest| {
            matches!(
                rest,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    });
    if is_device {
        return false;
    }
    let mut components = Path::new(name).components();
    matches!(
        (components.next(), components.next()),
        (Some(Component::Normal(part)), None) if part == OsStr::new(name)
    )
}

fn note_mime_type(name: &str) -> &'static str {
    if Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
    {
        "text/markdown; charset=utf-8"
    } else {
        "text/plain; charset=utf-8"
    }
}

fn random_hex_id() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|err| io::Error::other(format!("OS RNG failed: {err}")))?;
    let mut hex = String::with_capacity(32);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

fn random_boundary() -> io::Result<String> {
    Ok(format!("notes-{}", random_hex_id()?))
}

fn escape_drive_query(input: &str) -> String {
    input.replace('\\', "\\\\").replace('\'', "\\'")
}

fn url_encode_segment(segment: &str) -> String {
    url::form_urlencoded::byte_serialize(segment.as_bytes()).collect()
}

fn parse_json<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> io::Result<T> {
    serde_json::from_slice(bytes).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Invalid Google Drive JSON response: {err}"),
        )
    })
}

fn is_rate_limit_body(body: &[u8]) -> bool {
    let Ok(envelope) = serde_json::from_slice::<DriveErrorEnvelope>(body) else {
        return false;
    };
    envelope.error.is_some_and(|err| {
        err.errors.iter().any(|r| {
            matches!(
                r.reason.as_deref(),
                Some("rateLimitExceeded" | "userRateLimitExceeded")
            )
        })
    })
}

fn is_already_exists_body(body: &[u8]) -> bool {
    let Ok(envelope) = serde_json::from_slice::<DriveErrorEnvelope>(body) else {
        return false;
    };
    envelope.error.is_some_and(|err| {
        err.errors
            .iter()
            .any(|r| r.reason.as_deref() == Some("alreadyExists"))
    })
}

fn is_transient_ureq_error(err: &ureq::Error) -> bool {
    matches!(
        err,
        ureq::Error::Io(_) | ureq::Error::Timeout(_) | ureq::Error::ConnectionFailed
    )
}

fn map_ureq_error(err: ureq::Error) -> io::Error {
    match err {
        ureq::Error::Io(io_err) => io_err,
        other => io::Error::other(other.to_string()),
    }
}

fn map_drive_http_error(status: u16, body: &[u8]) -> io::Error {
    let detail = serde_json::from_slice::<DriveErrorEnvelope>(body)
        .ok()
        .and_then(|e| e.error)
        .and_then(|e| e.message)
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| String::from_utf8_lossy(body).trim().to_string());

    let msg = if detail.is_empty() {
        format!("Google Drive API error (HTTP {status})")
    } else {
        format!("Google Drive API error (HTTP {status}): {detail}")
    };

    match status {
        401 | 403 => io::Error::new(io::ErrorKind::PermissionDenied, msg),
        404 => io::Error::new(io::ErrorKind::NotFound, msg),
        _ => io::Error::other(msg),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Clone, Debug)]
    struct MockEntry {
        item: RemoteItem,
        content: Vec<u8>,
    }

    #[derive(Default)]
    struct MockDriveState {
        next_id: u64,
        next_seq: u64,
        entries: HashMap<String, MockEntry>,
        change_log: Vec<(u64, RemoteItem)>,
    }

    struct MockDriveApi {
        state: Mutex<MockDriveState>,
    }

    impl MockDriveApi {
        fn new() -> Self {
            Self {
                state: Mutex::new(MockDriveState {
                    next_id: 1,
                    next_seq: 1,
                    entries: HashMap::new(),
                    change_log: Vec::new(),
                }),
            }
        }

        fn next_id_locked(st: &mut MockDriveState, prefix: &str) -> String {
            let id = format!("{prefix}-{}", st.next_id);
            st.next_id += 1;
            id
        }

        fn record_change_locked(st: &mut MockDriveState, item: RemoteItem) {
            let seq = st.next_seq;
            st.next_seq += 1;
            st.change_log.push((seq, item));
        }

        fn seed_folder(&self, parent_id: &str, name: &str) -> String {
            let mut st = self.state.lock().unwrap();
            let id = Self::next_id_locked(&mut st, "folder");
            let item = RemoteItem {
                id: id.clone(),
                name: name.to_string(),
                parent_id: Some(parent_id.to_string()),
                is_folder: true,
                trashed: false,
                md5_checksum: None,
                modified_time: Some(format!("t-{}", st.next_seq)),
            };
            st.entries.insert(
                id.clone(),
                MockEntry {
                    item: item.clone(),
                    content: Vec::new(),
                },
            );
            Self::record_change_locked(&mut st, item);
            id
        }

        fn seed_file(&self, parent_id: &str, name: &str, content: &[u8]) -> String {
            let mut st = self.state.lock().unwrap();
            let id = Self::next_id_locked(&mut st, "file");
            let item = RemoteItem {
                id: id.clone(),
                name: name.to_string(),
                parent_id: Some(parent_id.to_string()),
                is_folder: false,
                trashed: false,
                md5_checksum: Some(hash_revision(content)),
                modified_time: Some(format!("t-{}", st.next_seq)),
            };
            st.entries.insert(
                id.clone(),
                MockEntry {
                    item: item.clone(),
                    content: content.to_vec(),
                },
            );
            Self::record_change_locked(&mut st, item);
            id
        }

        fn remote_update(&self, file_id: &str, content: &[u8]) {
            let mut st = self.state.lock().unwrap();
            let seq = st.next_seq;
            let entry = st.entries.get_mut(file_id).unwrap();
            entry.content = content.to_vec();
            entry.item.md5_checksum = Some(hash_revision(content));
            entry.item.modified_time = Some(format!("t-{seq}"));
            let item = entry.item.clone();
            Self::record_change_locked(&mut st, item);
        }

        fn remote_trash(&self, file_id: &str) {
            let mut st = self.state.lock().unwrap();
            let seq = st.next_seq;
            let entry = st.entries.get_mut(file_id).unwrap();
            entry.item.trashed = true;
            entry.item.modified_time = Some(format!("t-{seq}"));
            let item = entry.item.clone();
            Self::record_change_locked(&mut st, item);
        }

        fn remote_move_or_rename(
            &self,
            item_id: &str,
            new_parent_id: Option<&str>,
            new_name: &str,
        ) {
            let mut st = self.state.lock().unwrap();
            let seq = st.next_seq;
            let entry = st.entries.get_mut(item_id).unwrap();
            if let Some(pid) = new_parent_id {
                entry.item.parent_id = Some(pid.to_string());
            }
            entry.item.name = new_name.to_string();
            entry.item.modified_time = Some(format!("t-{seq}"));
            let item = entry.item.clone();
            Self::record_change_locked(&mut st, item);
        }

        fn get_file_by_path(&self, root_id: &str, rel_path: &str) -> Option<MockEntry> {
            let st = self.state.lock().unwrap();
            let mut parts = rel_path.split('/').peekable();
            let mut parent = root_id.to_string();
            while let Some(part) = parts.next() {
                let is_last = parts.peek().is_none();
                let found = st.entries.values().find(|e| {
                    !e.item.trashed
                        && e.item.parent_id.as_deref() == Some(parent.as_str())
                        && e.item.name == part
                        && e.item.is_folder == !is_last
                })?;
                if is_last {
                    return Some(found.clone());
                }
                parent = found.item.id.clone();
            }
            None
        }
    }

    impl DriveApi for MockDriveApi {
        fn find_or_create_root_folder(
            &self,
            name: &str,
            hint_id: Option<&str>,
        ) -> io::Result<String> {
            let mut st = self.state.lock().unwrap();
            if let Some(hint) = hint_id
                && let Some(entry) = st.entries.get(hint)
                && !entry.item.trashed
                && entry.item.is_folder
                && entry.item.name == name
            {
                return Ok(hint.to_string());
            }
            if let Some(existing) = st.entries.values().find(|e| {
                !e.item.trashed
                    && e.item.is_folder
                    && e.item.parent_id.as_deref() == Some("root")
                    && e.item.name == name
            }) {
                return Ok(existing.item.id.clone());
            }
            let id = Self::next_id_locked(&mut st, "root-folder");
            let item = RemoteItem {
                id: id.clone(),
                name: name.to_string(),
                parent_id: Some("root".to_string()),
                is_folder: true,
                trashed: false,
                md5_checksum: None,
                modified_time: Some(format!("t-{}", st.next_seq)),
            };
            st.entries.insert(
                id.clone(),
                MockEntry {
                    item: item.clone(),
                    content: Vec::new(),
                },
            );
            Self::record_change_locked(&mut st, item);
            Ok(id)
        }

        fn list_children(&self, folder_id: &str) -> io::Result<Vec<RemoteItem>> {
            let st = self.state.lock().unwrap();
            Ok(st
                .entries
                .values()
                .filter(|e| !e.item.trashed && e.item.parent_id.as_deref() == Some(folder_id))
                .map(|e| e.item.clone())
                .collect())
        }

        fn get_start_page_token(&self) -> io::Result<String> {
            let st = self.state.lock().unwrap();
            Ok(st.next_seq.to_string())
        }

        fn list_changes(&self, page_token: &str) -> io::Result<(Vec<RemoteItem>, String)> {
            let st = self.state.lock().unwrap();
            let since: u64 = page_token.parse().unwrap_or(0);
            let changed = st
                .change_log
                .iter()
                .filter(|(seq, _)| *seq >= since)
                .map(|(_, item)| item.clone())
                .collect();
            Ok((changed, st.next_seq.to_string()))
        }

        fn download_file(&self, file_id: &str) -> io::Result<Vec<u8>> {
            let st = self.state.lock().unwrap();
            st.entries
                .get(file_id)
                .map(|e| e.content.clone())
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing file"))
        }

        fn create_folder(&self, parent_id: &str, name: &str) -> io::Result<RemoteItem> {
            let mut st = self.state.lock().unwrap();
            let id = Self::next_id_locked(&mut st, "folder");
            let item = RemoteItem {
                id: id.clone(),
                name: name.to_string(),
                parent_id: Some(parent_id.to_string()),
                is_folder: true,
                trashed: false,
                md5_checksum: None,
                modified_time: Some(format!("t-{}", st.next_seq)),
            };
            st.entries.insert(
                id,
                MockEntry {
                    item: item.clone(),
                    content: Vec::new(),
                },
            );
            Self::record_change_locked(&mut st, item.clone());
            Ok(item)
        }

        fn create_file(
            &self,
            parent_id: &str,
            name: &str,
            content: &[u8],
        ) -> io::Result<RemoteItem> {
            let mut st = self.state.lock().unwrap();
            let id = Self::next_id_locked(&mut st, "file");
            let item = RemoteItem {
                id: id.clone(),
                name: name.to_string(),
                parent_id: Some(parent_id.to_string()),
                is_folder: false,
                trashed: false,
                md5_checksum: Some(hash_revision(content)),
                modified_time: Some(format!("t-{}", st.next_seq)),
            };
            st.entries.insert(
                id,
                MockEntry {
                    item: item.clone(),
                    content: content.to_vec(),
                },
            );
            Self::record_change_locked(&mut st, item.clone());
            Ok(item)
        }

        fn update_file(&self, file_id: &str, content: &[u8]) -> io::Result<RemoteItem> {
            let mut st = self.state.lock().unwrap();
            let seq = st.next_seq;
            let entry = st
                .entries
                .get_mut(file_id)
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing file"))?;
            entry.content = content.to_vec();
            entry.item.md5_checksum = Some(hash_revision(content));
            entry.item.modified_time = Some(format!("t-{seq}"));
            let item = entry.item.clone();
            Self::record_change_locked(&mut st, item.clone());
            Ok(item)
        }

        fn trash_file(&self, file_id: &str) -> io::Result<()> {
            let mut st = self.state.lock().unwrap();
            let seq = st.next_seq;
            let Some(entry) = st.entries.get_mut(file_id) else {
                return Err(io::Error::new(io::ErrorKind::NotFound, "missing file"));
            };
            entry.item.trashed = true;
            entry.item.modified_time = Some(format!("t-{seq}"));
            let item = entry.item.clone();
            Self::record_change_locked(&mut st, item);
            Ok(())
        }
    }

    #[test]
    fn bootstrap_pulls_remote_pushes_local_and_ignores_non_notes() {
        let dir = tempfile::tempdir().unwrap();
        let api = MockDriveApi::new();
        let root_id = api.find_or_create_root_folder("Notes", None).unwrap();

        api.seed_file(&root_id, "from-drive.md", b"# Remote\n");
        api.seed_file(&root_id, "shared.txt", b"identical");
        api.seed_file(&root_id, "ignored.png", b"\x89PNG");
        api.seed_file(&root_id, ".hidden.md", b"secret");

        fs::write(dir.path().join("local-only.md"), b"# Local\n").unwrap();
        fs::write(dir.path().join("shared.txt"), b"identical").unwrap();
        fs::write(dir.path().join("ignored.pdf"), b"%PDF").unwrap();
        fs::write(dir.path().join(".dotfile.md"), b"ignored").unwrap();

        let report = sync_once(&api, dir.path(), "Notes", None).unwrap();
        assert_eq!(
            report,
            DriveSyncReport {
                folder_id: root_id.clone(),
                pulled: 1,
                pushed: 1,
                deleted_local: 0,
                deleted_remote: 0,
                conflicts: 0,
            }
        );

        assert_eq!(
            fs::read(dir.path().join("from-drive.md")).unwrap(),
            b"# Remote\n"
        );
        assert!(!dir.path().join("ignored.png").exists());
        assert!(!dir.path().join(".hidden.md").exists());
        assert!(dir.path().join(STATE_FILE_NAME).exists());

        let pushed = api.get_file_by_path(&root_id, "local-only.md").unwrap();
        assert_eq!(pushed.content, b"# Local\n");
        assert!(api.get_file_by_path(&root_id, "ignored.pdf").is_none());
        assert!(api.get_file_by_path(&root_id, ".dotfile.md").is_none());

        // Subsequent no-op sync produces zero changes.
        let noop = sync_once(&api, dir.path(), "Notes", Some(&root_id)).unwrap();
        assert_eq!(
            noop,
            DriveSyncReport {
                folder_id: root_id,
                ..Default::default()
            }
        );
    }

    #[test]
    fn incremental_local_edit_pushes_and_local_delete_trashes_remote() {
        let dir = tempfile::tempdir().unwrap();
        let api = MockDriveApi::new();
        let root_id = api.find_or_create_root_folder("Notes", None).unwrap();
        let f1 = api.seed_file(&root_id, "edit-me.md", b"v1");
        let f2 = api.seed_file(&root_id, "delete-me.md", b"bye");

        sync_once(&api, dir.path(), "Notes", None).unwrap();

        fs::write(dir.path().join("edit-me.md"), b"v2").unwrap();
        fs::remove_file(dir.path().join("delete-me.md")).unwrap();

        let report = sync_once(&api, dir.path(), "Notes", None).unwrap();
        assert_eq!(
            report,
            DriveSyncReport {
                folder_id: root_id,
                pulled: 0,
                pushed: 1,
                deleted_local: 0,
                deleted_remote: 1,
                conflicts: 0,
            }
        );

        assert_eq!(api.download_file(&f1).unwrap(), b"v2");
        assert!(api.state.lock().unwrap().entries[&f2].item.trashed);
    }

    #[test]
    fn incremental_remote_edit_pulls_and_remote_trash_deletes_local() {
        let dir = tempfile::tempdir().unwrap();
        let api = MockDriveApi::new();
        let root_id = api.find_or_create_root_folder("Notes", None).unwrap();
        let f1 = api.seed_file(&root_id, "remote-edit.md", b"initial");
        let f2 = api.seed_file(&root_id, "remote-delete.md", b"to remove");

        sync_once(&api, dir.path(), "Notes", None).unwrap();

        api.remote_update(&f1, b"updated from phone");
        api.remote_trash(&f2);

        let report = sync_once(&api, dir.path(), "Notes", None).unwrap();
        assert_eq!(
            report,
            DriveSyncReport {
                folder_id: root_id,
                pulled: 1,
                pushed: 0,
                deleted_local: 1,
                deleted_remote: 0,
                conflicts: 0,
            }
        );

        assert_eq!(
            fs::read(dir.path().join("remote-edit.md")).unwrap(),
            b"updated from phone"
        );
        assert!(!dir.path().join("remote-delete.md").exists());
    }

    #[test]
    fn nested_subfolders_sync_both_directions() {
        let dir = tempfile::tempdir().unwrap();
        let api = MockDriveApi::new();
        let root_id = api.find_or_create_root_folder("Notes", None).unwrap();

        let work_id = api.seed_folder(&root_id, "Work");
        let q1_id = api.seed_folder(&work_id, "Q1");
        api.seed_file(&q1_id, "roadmap.md", b"Q1 goals");

        fs::create_dir_all(dir.path().join("Personal/Journal")).unwrap();
        fs::write(dir.path().join("Personal/Journal/day1.txt"), b"Hello").unwrap();

        let bootstrap = sync_once(&api, dir.path(), "Notes", None).unwrap();
        assert_eq!(bootstrap.pulled, 1);
        assert_eq!(bootstrap.pushed, 1);
        assert_eq!(
            fs::read(dir.path().join("Work/Q1/roadmap.md")).unwrap(),
            b"Q1 goals"
        );
        assert_eq!(
            api.get_file_by_path(&root_id, "Personal/Journal/day1.txt")
                .unwrap()
                .content,
            b"Hello"
        );

        // Incremental nested remote folder + file creation.
        let projects_id = api.seed_folder(&root_id, "Projects");
        let app_id = api.seed_folder(&projects_id, "App");
        api.seed_file(&app_id, "spec.md", b"Spec v1");

        let inc = sync_once(&api, dir.path(), "Notes", None).unwrap();
        assert_eq!(inc.pulled, 1);
        assert_eq!(
            fs::read(dir.path().join("Projects/App/spec.md")).unwrap(),
            b"Spec v1"
        );
    }

    #[test]
    fn three_way_conflict_preserves_both_versions_and_increments_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let api = MockDriveApi::new();
        let root_id = api.find_or_create_root_folder("Notes", None).unwrap();
        let file_id = api.seed_file(&root_id, "meeting.md", b"base");

        sync_once(&api, dir.path(), "Notes", None).unwrap();

        // First concurrent edit on both sides.
        fs::write(dir.path().join("meeting.md"), b"local v1").unwrap();
        api.remote_update(&file_id, b"remote v1");

        let r1 = sync_once(&api, dir.path(), "Notes", None).unwrap();
        assert_eq!(
            r1,
            DriveSyncReport {
                folder_id: root_id.clone(),
                pulled: 0,
                pushed: 0,
                deleted_local: 0,
                deleted_remote: 0,
                conflicts: 1,
            }
        );
        assert_eq!(fs::read(dir.path().join("meeting.md")).unwrap(), b"remote v1");
        assert_eq!(
            fs::read(dir.path().join("meeting (conflict).md")).unwrap(),
            b"local v1"
        );
        assert_eq!(
            api.get_file_by_path(&root_id, "meeting (conflict).md")
                .unwrap()
                .content,
            b"local v1"
        );

        // Second concurrent edit creates `meeting (conflict 2).md`.
        fs::write(dir.path().join("meeting.md"), b"local v2").unwrap();
        api.remote_update(&file_id, b"remote v2");

        let r2 = sync_once(&api, dir.path(), "Notes", None).unwrap();
        assert_eq!(r2.conflicts, 1);
        assert_eq!(fs::read(dir.path().join("meeting.md")).unwrap(), b"remote v2");
        assert_eq!(
            fs::read(dir.path().join("meeting (conflict 2).md")).unwrap(),
            b"local v2"
        );
        assert_eq!(
            api.get_file_by_path(&root_id, "meeting (conflict 2).md")
                .unwrap()
                .content,
            b"local v2"
        );
    }

    #[test]
    fn b2_rejects_windows_drive_prefixes_and_unsafe_segments() {
        for unsafe_name in [
            "",
            ".",
            "..",
            ".hidden.md",
            "trailing-space.md ",
            "trailing-dot.",
            "C:drive.md",
            "D:folder",
            "bad/slash.md",
            "bad\\backslash.md",
            "bad\0nul.md",
            "bad<angle>.md",
            "bad|pipe.md",
            "bad?q.md",
            "bad*star.md",
            "line\nctrl.md",
            "CON.md",
            "nul.txt",
            "COM1",
        ] {
            assert!(
                !is_safe_segment(unsafe_name),
                "expected {unsafe_name:?} to be rejected"
            );
        }

        for safe_name in [
            "Note.md",
            " leading-space.md",
            "meeting (conflict).md",
            "Work-Q1_2026",
            "a.txt",
        ] {
            assert!(
                is_safe_segment(safe_name),
                "expected {safe_name:?} to be accepted"
            );
        }

        // Unsafe remote file/folder names must never be written to mirror_dir.
        let dir = tempfile::tempdir().unwrap();
        let api = MockDriveApi::new();
        let root_id = api.find_or_create_root_folder("Notes", None).unwrap();
        api.seed_file(&root_id, "C:escape.md", b"evil");
        api.seed_folder(&root_id, "D:bad");
        api.seed_file(&root_id, "good.md", b"ok");

        let report = sync_once(&api, dir.path(), "Notes", None).unwrap();
        assert_eq!(report.pulled, 1);
        assert_eq!(fs::read(dir.path().join("good.md")).unwrap(), b"ok");
        assert!(!dir.path().join("C:escape.md").exists());
        assert!(!dir.path().join("D:bad").exists());
    }

    #[cfg(unix)]
    #[test]
    fn b2_rejects_symlink_escape_for_mirror_parent_dir_and_target() {
        use std::os::unix::fs::symlink;

        // 1. Mirror directory itself is a symlink -> rejected.
        let outside = tempfile::tempdir().unwrap();
        let base = tempfile::tempdir().unwrap();
        let linked_mirror = base.path().join("mirror-link");
        symlink(outside.path(), &linked_mirror).unwrap();
        let api = MockDriveApi::new();
        let err = sync_once(&api, &linked_mirror, "Notes", None).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        // 2. Existing subdirectory inside mirror is a symlink -> remote pull refuses to write through it.
        let mirror = base.path().join("real-mirror");
        fs::create_dir_all(&mirror).unwrap();
        symlink(outside.path(), mirror.join("Sub")).unwrap();
        let sub_id = api.find_or_create_root_folder("Notes", None).unwrap();
        let remote_sub = api.seed_folder(&sub_id, "Sub");
        api.seed_file(&remote_sub, "secret.md", b"pwned");

        let err = sync_once(&api, &mirror, "Notes", None).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(!outside.path().join("secret.md").exists());

        // 3. Target note file is a symlink -> remote overwrite refuses to follow it.
        let mirror2 = base.path().join("real-mirror-2");
        fs::create_dir_all(&mirror2).unwrap();
        let target_outside = outside.path().join("victim.md");
        fs::write(&target_outside, b"original").unwrap();
        let api2 = MockDriveApi::new();
        let root2 = api2.find_or_create_root_folder("Notes", None).unwrap();
        let file_id = api2.seed_file(&root2, "note.md", b"v1");
        sync_once(&api2, &mirror2, "Notes", None).unwrap();

        fs::remove_file(mirror2.join("note.md")).unwrap();
        symlink(&target_outside, mirror2.join("note.md")).unwrap();
        api2.remote_update(&file_id, b"overwritten");

        let err = sync_once(&api2, &mirror2, "Notes", None).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(fs::read(&target_outside).unwrap(), b"original");
    }

    type DownloadHook<'a> = Box<dyn FnMut(&str) + Send + 'a>;

    struct RacingDriveApi<'a> {
        inner: &'a MockDriveApi,
        on_download: Mutex<Option<DownloadHook<'a>>>,
    }

    impl<'a> RacingDriveApi<'a> {
        fn new(inner: &'a MockDriveApi, hook: impl FnMut(&str) + Send + 'a) -> Self {
            Self {
                inner,
                on_download: Mutex::new(Some(Box::new(hook))),
            }
        }
    }

    impl DriveApi for RacingDriveApi<'_> {
        fn find_or_create_root_folder(&self, name: &str, hint_id: Option<&str>) -> io::Result<String> {
            self.inner.find_or_create_root_folder(name, hint_id)
        }
        fn list_children(&self, folder_id: &str) -> io::Result<Vec<RemoteItem>> {
            self.inner.list_children(folder_id)
        }
        fn get_start_page_token(&self) -> io::Result<String> {
            self.inner.get_start_page_token()
        }
        fn list_changes(&self, page_token: &str) -> io::Result<(Vec<RemoteItem>, String)> {
            self.inner.list_changes(page_token)
        }
        fn download_file(&self, file_id: &str) -> io::Result<Vec<u8>> {
            let bytes = self.inner.download_file(file_id)?;
            if let Some(mut hook) = self.on_download.lock().unwrap().take() {
                hook(file_id);
            }
            Ok(bytes)
        }
        fn create_folder(&self, parent_id: &str, name: &str) -> io::Result<RemoteItem> {
            self.inner.create_folder(parent_id, name)
        }
        fn create_file(&self, parent_id: &str, name: &str, content: &[u8]) -> io::Result<RemoteItem> {
            self.inner.create_file(parent_id, name, content)
        }
        fn update_file(&self, file_id: &str, content: &[u8]) -> io::Result<RemoteItem> {
            self.inner.update_file(file_id, content)
        }
        fn trash_file(&self, file_id: &str) -> io::Result<()> {
            self.inner.trash_file(file_id)
        }
    }

    #[test]
    fn b3_concurrent_local_save_during_download_preserves_conflict_under_lock() {
        let vault_root = tempfile::tempdir().unwrap();
        let mirror_dir = vault_root.path().join("Drive");
        let api = MockDriveApi::new();
        let root_id = api.find_or_create_root_folder("Notes", None).unwrap();
        let file_id = api.seed_file(&root_id, "shared.md", b"v1");

        sync_once_with_options(&api, &mirror_dir, "Notes", None, Some(vault_root.path()), None)
            .unwrap();

        api.remote_update(&file_id, b"remote v2");

        // Simulate NotesApp/notes-mcp acquiring the vault write lock and saving while download_file is in flight.
        let mirror_clone = mirror_dir.clone();
        let vault_clone = vault_root.path().to_path_buf();
        let racing_api = RacingDriveApi::new(&api, move |_| {
            let _lock = lock_vault_writes(&vault_clone).unwrap();
            fs::write(mirror_clone.join("shared.md"), b"concurrent local save").unwrap();
        });

        let report = sync_once_with_options(
            &racing_api,
            &mirror_dir,
            "Notes",
            None,
            Some(vault_root.path()),
            None,
        )
        .unwrap();

        assert_eq!(report.conflicts, 1);
        assert_eq!(report.pulled, 0);
        assert_eq!(fs::read(mirror_dir.join("shared.md")).unwrap(), b"remote v2");
        assert_eq!(
            fs::read(mirror_dir.join("shared (conflict).md")).unwrap(),
            b"concurrent local save"
        );
        assert_eq!(
            api.get_file_by_path(&root_id, "shared (conflict).md")
                .unwrap()
                .content,
            b"concurrent local save"
        );
    }

    struct TrashRaceDriveApi<'a> {
        inner: &'a MockDriveApi,
        on_list_changes: Mutex<Option<Box<dyn FnMut() + Send + 'a>>>,
    }

    impl<'a> TrashRaceDriveApi<'a> {
        fn new(inner: &'a MockDriveApi, hook: impl FnMut() + Send + 'a) -> Self {
            Self {
                inner,
                on_list_changes: Mutex::new(Some(Box::new(hook))),
            }
        }
    }

    impl DriveApi for TrashRaceDriveApi<'_> {
        fn find_or_create_root_folder(&self, name: &str, hint_id: Option<&str>) -> io::Result<String> {
            self.inner.find_or_create_root_folder(name, hint_id)
        }
        fn list_children(&self, folder_id: &str) -> io::Result<Vec<RemoteItem>> {
            self.inner.list_children(folder_id)
        }
        fn get_start_page_token(&self) -> io::Result<String> {
            self.inner.get_start_page_token()
        }
        fn list_changes(&self, page_token: &str) -> io::Result<(Vec<RemoteItem>, String)> {
            let res = self.inner.list_changes(page_token)?;
            if let Some(mut hook) = self.on_list_changes.lock().unwrap().take() {
                hook();
            }
            Ok(res)
        }
        fn download_file(&self, file_id: &str) -> io::Result<Vec<u8>> {
            self.inner.download_file(file_id)
        }
        fn create_folder(&self, parent_id: &str, name: &str) -> io::Result<RemoteItem> {
            self.inner.create_folder(parent_id, name)
        }
        fn create_file(&self, parent_id: &str, name: &str, content: &[u8]) -> io::Result<RemoteItem> {
            self.inner.create_file(parent_id, name, content)
        }
        fn update_file(&self, file_id: &str, content: &[u8]) -> io::Result<RemoteItem> {
            self.inner.update_file(file_id, content)
        }
        fn trash_file(&self, file_id: &str) -> io::Result<()> {
            self.inner.trash_file(file_id)
        }
    }

    #[test]
    fn b3_concurrent_local_save_during_remote_trash_keeps_and_pushes_note() {
        let vault_root = tempfile::tempdir().unwrap();
        let mirror_dir = vault_root.path().join("Drive");
        let api = MockDriveApi::new();
        let root_id = api.find_or_create_root_folder("Notes", None).unwrap();
        let file_id = api.seed_file(&root_id, "vital.md", b"v1");

        sync_once_with_options(&api, &mirror_dir, "Notes", None, Some(vault_root.path()), None)
            .unwrap();

        api.remote_trash(&file_id);

        // User saves a new revision while list_changes was in flight.
        let mirror_clone = mirror_dir.clone();
        let vault_clone = vault_root.path().to_path_buf();
        let racing_api = TrashRaceDriveApi::new(&api, move || {
            let _lock = lock_vault_writes(&vault_clone).unwrap();
            fs::write(mirror_clone.join("vital.md"), b"new local edit").unwrap();
        });

        let report = sync_once_with_options(
            &racing_api,
            &mirror_dir,
            "Notes",
            None,
            Some(vault_root.path()),
            None,
        )
        .unwrap();

        assert_eq!(report.deleted_local, 0);
        assert_eq!(report.pushed, 1);
        assert_eq!(
            fs::read(mirror_dir.join("vital.md")).unwrap(),
            b"new local edit"
        );
        assert_eq!(
            api.get_file_by_path(&root_id, "vital.md").unwrap().content,
            b"new local edit"
        );
    }

    #[test]
    fn b5_self_echo_does_not_resurrect_deleted_or_renamed_note() {
        let dir = tempfile::tempdir().unwrap();
        let api = MockDriveApi::new();
        let root_id = api.find_or_create_root_folder("Notes", None).unwrap();

        // Sync 1: push two new local files; MockDriveApi's start_page_token was captured
        // before the uploads so Sync 2's changes.list will emit self-echo events for both!
        fs::write(dir.path().join("ephemeral.md"), b"delete me soon").unwrap();
        fs::write(dir.path().join("old-name.md"), b"rename me").unwrap();
        let r1 = sync_once(&api, dir.path(), "Notes", None).unwrap();
        assert_eq!(r1.pushed, 2);

        // Locally delete one and rename the other right after Sync 1.
        fs::remove_file(dir.path().join("ephemeral.md")).unwrap();
        fs::rename(dir.path().join("old-name.md"), dir.path().join("new-name.md")).unwrap();

        // Sync 2: self-echoes must NOT resurrect `ephemeral.md` or `old-name.md`.
        let r2 = sync_once(&api, dir.path(), "Notes", None).unwrap();
        assert_eq!(r2.pulled, 0);
        assert_eq!(r2.deleted_remote, 2);
        assert_eq!(r2.pushed, 1);

        assert!(!dir.path().join("ephemeral.md").exists());
        assert!(!dir.path().join("old-name.md").exists());
        assert_eq!(fs::read(dir.path().join("new-name.md")).unwrap(), b"rename me");
        assert!(api.get_file_by_path(&root_id, "ephemeral.md").is_none());
        assert!(api.get_file_by_path(&root_id, "old-name.md").is_none());
        assert_eq!(
            api.get_file_by_path(&root_id, "new-name.md").unwrap().content,
            b"rename me"
        );
    }

    #[test]
    fn b5_genuine_remote_edit_after_local_delete_still_pulls() {
        let dir = tempfile::tempdir().unwrap();
        let api = MockDriveApi::new();
        let root_id = api.find_or_create_root_folder("Notes", None).unwrap();

        fs::write(dir.path().join("note.md"), b"v1").unwrap();
        sync_once(&api, dir.path(), "Notes", None).unwrap();
        let remote_id = api.get_file_by_path(&root_id, "note.md").unwrap().item.id;

        // Deleted locally, genuinely updated remotely -> should pull the new remote edit.
        fs::remove_file(dir.path().join("note.md")).unwrap();
        api.remote_update(&remote_id, b"v2 from phone");

        let r2 = sync_once(&api, dir.path(), "Notes", None).unwrap();
        assert_eq!(r2.pulled, 1);
        assert_eq!(r2.deleted_remote, 0);
        assert_eq!(fs::read(dir.path().join("note.md")).unwrap(), b"v2 from phone");
    }

    #[test]
    fn b6_remote_folder_rename_and_move_updates_local_tree_and_descendant_state() {
        let dir = tempfile::tempdir().unwrap();
        let api = MockDriveApi::new();
        let root_id = api.find_or_create_root_folder("Notes", None).unwrap();
        let work_id = api.seed_folder(&root_id, "Work");
        let q1_id = api.seed_folder(&work_id, "Q1");
        let roadmap_id = api.seed_file(&q1_id, "roadmap.md", b"initial");

        sync_once(&api, dir.path(), "Notes", None).unwrap();
        assert_eq!(fs::read(dir.path().join("Work/Q1/roadmap.md")).unwrap(), b"initial");

        // Remote renames Work -> Projects, creates Archive, and moves Q1 into Archive/Q1.
        api.remote_move_or_rename(&work_id, Some(&root_id), "Projects");
        let archive_id = api.seed_folder(&root_id, "Archive");
        api.remote_move_or_rename(&q1_id, Some(&archive_id), "Q1-2026");

        let r2 = sync_once(&api, dir.path(), "Notes", None).unwrap();
        assert_eq!(r2.deleted_remote, 0);
        assert_eq!(r2.pulled, 0);
        assert!(!dir.path().join("Work").exists());
        assert!(dir.path().join("Projects").is_dir());
        assert_eq!(
            fs::read(dir.path().join("Archive/Q1-2026/roadmap.md")).unwrap(),
            b"initial"
        );

        // Subsequent local edit at the moved path must update the existing remote file ID.
        fs::write(dir.path().join("Archive/Q1-2026/roadmap.md"), b"updated locally").unwrap();
        let r3 = sync_once(&api, dir.path(), "Notes", None).unwrap();
        assert_eq!(r3.pushed, 1);
        assert_eq!(api.download_file(&roadmap_id).unwrap(), b"updated locally");
    }

    #[test]
    fn b6_remote_folder_swap_handles_cycle_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let api = MockDriveApi::new();
        let root_id = api.find_or_create_root_folder("Notes", None).unwrap();
        let a_id = api.seed_folder(&root_id, "Alpha");
        let b_id = api.seed_folder(&root_id, "Beta");
        api.seed_file(&a_id, "a.md", b"from alpha");
        api.seed_file(&b_id, "b.md", b"from beta");

        sync_once(&api, dir.path(), "Notes", None).unwrap();

        api.remote_move_or_rename(&a_id, Some(&root_id), "Beta");
        api.remote_move_or_rename(&b_id, Some(&root_id), "Alpha");

        let r2 = sync_once(&api, dir.path(), "Notes", None).unwrap();
        assert_eq!(r2.deleted_remote, 0);
        assert_eq!(fs::read(dir.path().join("Beta/a.md")).unwrap(), b"from alpha");
        assert_eq!(fs::read(dir.path().join("Alpha/b.md")).unwrap(), b"from beta");
    }

    fn spawn_mock_drive_http_server(
        handler: impl Fn(&str, &str, &[u8]) -> Option<(u16, String)> + Send + Sync + 'static,
    ) -> (String, std::sync::Arc<AtomicBool>, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::Arc;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = Vec::new();
                        let mut tmp = [0u8; 4096];
                        let header_end = loop {
                            let n = match stream.read(&mut tmp) {
                                Ok(0) | Err(_) => break None,
                                Ok(n) => n,
                            };
                            buf.extend_from_slice(&tmp[..n]);
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break Some(pos + 4);
                            }
                        };
                        let Some(header_end) = header_end else {
                            continue;
                        };
                        let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
                        let content_len: usize = headers
                            .lines()
                            .find_map(|line| {
                                let (k, v) = line.split_once(':')?;
                                k.trim()
                                    .eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        while buf.len() < header_end + content_len {
                            let n = match stream.read(&mut tmp) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => n,
                            };
                            buf.extend_from_slice(&tmp[..n]);
                        }
                        let first_line = headers.lines().next().unwrap_or("");
                        let mut parts = first_line.split_whitespace();
                        let method = parts.next().unwrap_or("");
                        let target = parts.next().unwrap_or("");
                        let body = &buf[header_end..buf.len().min(header_end + content_len)];

                        if let Some((status, resp_body)) = handler(method, target, body) {
                            let reason = match status {
                                200 => "OK",
                                404 => "Not Found",
                                409 => "Conflict",
                                503 => "Service Unavailable",
                                _ => "Error",
                            };
                            let resp = format!(
                                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                                resp_body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.flush();
                        }
                        // When handler returns None, drop stream without responding to simulate timeout/EOF.
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        (format!("http://{addr}"), stop, handle)
    }

    #[test]
    fn b7_http_create_folder_and_file_are_idempotent_across_retry_after_timeout() {
        use std::sync::Arc;

        #[derive(Default)]
        struct ServerState {
            generate_id_calls: usize,
            folder_post_ids: Vec<String>,
            file_post_ids: Vec<String>,
            patch_calls: usize,
            created_folder_id: Option<String>,
            created_file_id: Option<String>,
            created_file_content: Vec<u8>,
            collaborator_edited: bool,
        }

        fn extract_multipart_json_id(body: &[u8]) -> Option<String> {
            let text = String::from_utf8_lossy(body);
            let start = text.find("{\"")?;
            let end = text[start..].find("\r\n--")?;
            let json: serde_json::Value = serde_json::from_str(&text[start..start + end]).ok()?;
            json["id"].as_str().map(str::to_string)
        }

        let server_state = Arc::new(Mutex::new(ServerState::default()));
        let state_ref = Arc::clone(&server_state);

        let (base_url, stop, handle) = spawn_mock_drive_http_server(move |method, target, body| {
            let mut st = state_ref.lock().unwrap();
            if method == "PATCH" {
                st.patch_calls += 1;
                return Some((200, "{}".to_string()));
            }
            if method == "GET" && target.starts_with("/drive/v3/files/generateIds") {
                st.generate_id_calls += 1;
                // First generateIds call hits transient 503 to verify read-only retry.
                if st.generate_id_calls == 1 {
                    return Some((503, r#"{"error":{"message":"transient"}}"#.to_string()));
                }
                let id = if st.created_folder_id.is_none() {
                    "gen-fld-1"
                } else {
                    "gen-fil-1"
                };
                return Some((200, serde_json::json!({ "ids": [id] }).to_string()));
            }
            if method == "POST" && target.starts_with("/drive/v3/files") {
                let json: serde_json::Value = serde_json::from_slice(body).unwrap();
                let req_id = json["id"].as_str().unwrap().to_string();
                st.folder_post_ids.push(req_id.clone());
                if st.created_folder_id.as_deref() == Some(req_id.as_str()) {
                    return Some((
                        409,
                        r#"{"error":{"errors":[{"reason":"alreadyExists"}],"message":"File already exists"}}"#
                            .to_string(),
                    ));
                }
                st.created_folder_id = Some(req_id);
                // Simulate connection drop AFTER server committed the create.
                return None;
            }
            if method == "POST" && target.starts_with("/upload/drive/v3/files") {
                let req_id = extract_multipart_json_id(body).unwrap();
                st.file_post_ids.push(req_id.clone());
                if st.created_file_id.as_deref() == Some(req_id.as_str()) {
                    return Some((
                        409,
                        r#"{"error":{"errors":[{"reason":"alreadyExists"}],"message":"File already exists"}}"#
                            .to_string(),
                    ));
                }
                let text = String::from_utf8_lossy(body);
                if let Some(content_pos) = text.find("text/markdown; charset=utf-8\r\n\r\n") {
                    let after = &body[content_pos + "text/markdown; charset=utf-8\r\n\r\n".len()..];
                    if let Some(end) = after.windows(4).position(|w| w == b"\r\n--") {
                        st.created_file_content = after[..end].to_vec();
                    }
                }
                st.created_file_id = Some(req_id);
                // Simulate a subsequent collaborator edit landing after the first POST committed.
                st.created_file_content = b"# Collaborator edit\n".to_vec();
                st.collaborator_edited = true;
                // Simulate 503 after server committed the multipart upload.
                return Some((503, r#"{"error":{"message":"backend timeout"}}"#.to_string()));
            }
            if method == "GET" && target.starts_with("/drive/v3/files/gen-fld-1?") {
                return Some((
                    200,
                    serde_json::json!({
                        "id": "gen-fld-1",
                        "name": "Projects",
                        "parents": ["root-1"],
                        "mimeType": FOLDER_MIME_TYPE,
                        "trashed": false
                    })
                    .to_string(),
                ));
            }
            if method == "GET" && target.starts_with("/drive/v3/files/gen-fil-1?") {
                return Some((
                    200,
                    serde_json::json!({
                        "id": "gen-fil-1",
                        "name": "spec.md",
                        "parents": ["gen-fld-1"],
                        "mimeType": "text/markdown",
                        "trashed": false,
                        "md5Checksum": "collab-md5",
                        "modifiedTime": "2026-01-01T00:01:00Z"
                    })
                    .to_string(),
                ));
            }
            Some((404, r#"{"error":{"message":"unexpected"}}"#.to_string()))
        });

        let api = HttpDriveApi::with_base_urls(
            "token",
            format!("{base_url}/drive/v3"),
            format!("{base_url}/upload/drive/v3"),
        )
        .with_retry_delay(Duration::from_millis(5));

        let folder = api.create_folder("root-1", "Projects").unwrap();
        assert_eq!(folder.id, "gen-fld-1");
        assert_eq!(folder.name, "Projects");

        let file = api.create_file("gen-fld-1", "spec.md", b"# Spec\n").unwrap();
        assert_eq!(file.id, "gen-fil-1");
        assert_eq!(file.name, "spec.md");
        assert_eq!(file.md5_checksum.as_deref(), Some("collab-md5"));

        stop.store(true, Ordering::Relaxed);
        handle.join().unwrap();

        let st = server_state.lock().unwrap();
        assert_eq!(st.generate_id_calls, 3);
        assert_eq!(
            st.folder_post_ids,
            vec!["gen-fld-1".to_string(), "gen-fld-1".to_string()],
            "create_folder retries must reuse the exact same generated id"
        );
        assert_eq!(
            st.file_post_ids,
            vec!["gen-fil-1".to_string(), "gen-fil-1".to_string()],
            "create_file retries must reuse the exact same generated id"
        );
        assert_eq!(
            st.patch_calls, 0,
            "409 recovery must return existing metadata without issuing any PATCH"
        );
        assert!(st.collaborator_edited);
        assert_eq!(
            st.created_file_content, b"# Collaborator edit\n",
            "subsequent remote collaborator edit must never be overwritten"
        );
    }

    #[test]
    fn b7_http_create_file_retries_normally_when_first_attempt_failed_before_create() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;

        let post_attempts = Arc::new(AtomicUsize::new(0));
        let post_ref = Arc::clone(&post_attempts);
        let post_ids = Arc::new(Mutex::new(Vec::<String>::new()));
        let post_ids_ref = Arc::clone(&post_ids);

        let (base_url, stop, handle) = spawn_mock_drive_http_server(move |method, target, body| {
            if method == "GET" && target.starts_with("/drive/v3/files/generateIds") {
                return Some((200, r#"{"ids":["gen-retry-1"]}"#.to_string()));
            }
            if method == "POST" && target.starts_with("/upload/drive/v3/files") {
                let text = String::from_utf8_lossy(body);
                if let Some(start) = text.find("{\"")
                    && let Some(end) = text[start..].find("\r\n--")
                {
                    let json: serde_json::Value =
                        serde_json::from_str(&text[start..start + end]).unwrap();
                    post_ids_ref
                        .lock()
                        .unwrap()
                        .push(json["id"].as_str().unwrap().to_string());
                }
                let attempt = post_ref.fetch_add(1, Ordering::Relaxed);
                if attempt == 0 {
                    return Some((503, r#"{"error":{"message":"try again"}}"#.to_string()));
                }
                return Some((
                    200,
                    serde_json::json!({
                        "id": "gen-retry-1",
                        "name": "retry.md",
                        "parents": ["root-1"],
                        "mimeType": "text/markdown",
                        "trashed": false,
                        "md5Checksum": "def456",
                        "modifiedTime": "2026-01-01T00:00:00Z"
                    })
                    .to_string(),
                ));
            }
            Some((404, r#"{"error":{"message":"unexpected"}}"#.to_string()))
        });

        let api = HttpDriveApi::with_base_urls(
            "token",
            format!("{base_url}/drive/v3"),
            format!("{base_url}/upload/drive/v3"),
        )
        .with_retry_delay(Duration::from_millis(5));

        let created = api.create_file("root-1", "retry.md", b"hello").unwrap();
        stop.store(true, Ordering::Relaxed);
        handle.join().unwrap();

        assert_eq!(created.id, "gen-retry-1");
        assert_eq!(post_attempts.load(Ordering::Relaxed), 2);
        assert_eq!(
            *post_ids.lock().unwrap(),
            vec!["gen-retry-1".to_string(), "gen-retry-1".to_string()]
        );
    }

    #[test]
    fn b8_hint_id_with_mismatched_folder_name_is_not_reused() {
        let (base_url, stop, handle) = spawn_mock_drive_http_server(move |method, target, _body| {
            if method == "GET" && target.starts_with("/drive/v3/files/old-id?") {
                return Some((
                    200,
                    serde_json::json!({
                        "id": "old-id",
                        "name": "OldFolder",
                        "parents": ["root"],
                        "mimeType": FOLDER_MIME_TYPE,
                        "trashed": false
                    })
                    .to_string(),
                ));
            }
            if method == "GET" && target.starts_with("/drive/v3/files?") {
                return Some((
                    200,
                    serde_json::json!({
                        "files": [{
                            "id": "new-id",
                            "name": "NewFolder",
                            "parents": ["root"],
                            "mimeType": FOLDER_MIME_TYPE,
                            "trashed": false
                        }]
                    })
                    .to_string(),
                ));
            }
            Some((404, r#"{"error":{"message":"unexpected"}}"#.to_string()))
        });

        let api = HttpDriveApi::with_base_urls(
            "token",
            format!("{base_url}/drive/v3"),
            format!("{base_url}/upload/drive/v3"),
        )
        .with_retry_delay(Duration::from_millis(5));

        let resolved = api
            .find_or_create_root_folder("NewFolder", Some("old-id"))
            .unwrap();
        stop.store(true, Ordering::Relaxed);
        handle.join().unwrap();

        assert_eq!(resolved, "new-id");
    }

    #[test]
    fn b8_reconnect_with_changed_folder_name_resets_state_even_without_hint() {
        let dir = tempfile::tempdir().unwrap();
        let api = MockDriveApi::new();
        let old_root = api.find_or_create_root_folder("OldNotes", None).unwrap();
        let new_root = api.find_or_create_root_folder("NewNotes", None).unwrap();
        api.seed_file(&old_root, "old.md", b"from old");
        api.seed_file(&new_root, "new.md", b"from new");

        let r1 = sync_once(&api, dir.path(), "OldNotes", None).unwrap();
        assert_eq!(r1.folder_id, old_root);
        assert_eq!(fs::read(dir.path().join("old.md")).unwrap(), b"from old");

        // Reconnect custom mirror to a new Drive folder name without a folder_id_hint
        // (and also verify stale hint is ignored).
        let r2 = sync_once(&api, dir.path(), "NewNotes", None).unwrap();
        assert_eq!(r2.folder_id, new_root);
        assert_eq!(r2.pulled, 1);
        assert_eq!(r2.pushed, 1); // existing local `old.md` pushed to NewNotes cleanly
        assert_eq!(fs::read(dir.path().join("new.md")).unwrap(), b"from new");
        assert_eq!(
            api.get_file_by_path(&new_root, "old.md").unwrap().content,
            b"from old"
        );

        let saved_state = load_sync_state(&dir.path().join(STATE_FILE_NAME)).unwrap();
        assert_eq!(saved_state.folder_id, new_root);
        assert_eq!(saved_state.folder_name.as_deref(), Some("NewNotes"));
    }

    #[test]
    fn cancel_stops_sync_promptly_without_writing_state() {
        let dir = tempfile::tempdir().unwrap();
        let api = MockDriveApi::new();
        let root_id = api.find_or_create_root_folder("Notes", None).unwrap();
        api.seed_file(&root_id, "remote.md", b"hello");

        let cancel = AtomicBool::new(true);
        let err = sync_once_with_options(&api, dir.path(), "Notes", None, None, Some(&cancel))
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        assert!(!dir.path().join(STATE_FILE_NAME).exists());
        assert!(!dir.path().join("remote.md").exists());

        // Mid-sync cancellation while downloading stops before writing state or file.
        let cancel_mid = AtomicBool::new(false);
        let cancel_ref = &cancel_mid;
        let racing_api = RacingDriveApi::new(&api, move |_| {
            cancel_ref.store(true, Ordering::Relaxed);
        });
        let err = sync_once_with_options(
            &racing_api,
            dir.path(),
            "Notes",
            None,
            None,
            Some(&cancel_mid),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        assert!(!dir.path().join(STATE_FILE_NAME).exists());
        assert!(!dir.path().join("remote.md").exists());
    }

    #[test]
    fn b6_folder_swap_checkpoint_prevents_reswap_when_later_download_fails() {
        struct FailFirstDownloadApi<'a> {
            inner: &'a MockDriveApi,
            fail_next: AtomicBool,
        }

        impl DriveApi for FailFirstDownloadApi<'_> {
            fn find_or_create_root_folder(
                &self,
                name: &str,
                hint_id: Option<&str>,
            ) -> io::Result<String> {
                self.inner.find_or_create_root_folder(name, hint_id)
            }
            fn list_children(&self, folder_id: &str) -> io::Result<Vec<RemoteItem>> {
                self.inner.list_children(folder_id)
            }
            fn get_start_page_token(&self) -> io::Result<String> {
                self.inner.get_start_page_token()
            }
            fn list_changes(&self, page_token: &str) -> io::Result<(Vec<RemoteItem>, String)> {
                self.inner.list_changes(page_token)
            }
            fn download_file(&self, file_id: &str) -> io::Result<Vec<u8>> {
                if self.fail_next.swap(false, Ordering::Relaxed) {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "simulated download failure",
                    ));
                }
                self.inner.download_file(file_id)
            }
            fn create_folder(&self, parent_id: &str, name: &str) -> io::Result<RemoteItem> {
                self.inner.create_folder(parent_id, name)
            }
            fn create_file(
                &self,
                parent_id: &str,
                name: &str,
                content: &[u8],
            ) -> io::Result<RemoteItem> {
                self.inner.create_file(parent_id, name, content)
            }
            fn update_file(&self, file_id: &str, content: &[u8]) -> io::Result<RemoteItem> {
                self.inner.update_file(file_id, content)
            }
            fn trash_file(&self, file_id: &str) -> io::Result<()> {
                self.inner.trash_file(file_id)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let api = MockDriveApi::new();
        let root_id = api.find_or_create_root_folder("Notes", None).unwrap();
        let a_id = api.seed_folder(&root_id, "Alpha");
        let b_id = api.seed_folder(&root_id, "Beta");
        let a_file = api.seed_file(&a_id, "a.md", b"alpha v1");
        let b_file = api.seed_file(&b_id, "b.md", b"beta v1");

        sync_once(&api, dir.path(), "Notes", None).unwrap();
        let token_before_swap = load_sync_state(&dir.path().join(STATE_FILE_NAME))
            .unwrap()
            .start_page_token;

        // Swap Alpha <-> Beta AND update both files remotely so sync #2 must download.
        api.remote_move_or_rename(&a_id, Some(&root_id), "Beta");
        api.remote_move_or_rename(&b_id, Some(&root_id), "Alpha");
        api.remote_update(&a_file, b"alpha v2");
        api.remote_update(&b_file, b"beta v2");

        // Sync #2: folder swap runs, then file download fails.
        let failing_api = FailFirstDownloadApi {
            inner: &api,
            fail_next: AtomicBool::new(true),
        };
        let err = sync_once(&failing_api, dir.path(), "Notes", None).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);

        // Checkpoint must have persisted swapped folders/files while keeping prior token.
        let checkpoint = load_sync_state(&dir.path().join(STATE_FILE_NAME)).unwrap();
        assert_eq!(checkpoint.start_page_token, token_before_swap);
        assert_eq!(checkpoint.folders.get("Beta"), Some(&a_id));
        assert_eq!(checkpoint.folders.get("Alpha"), Some(&b_id));
        assert!(checkpoint.files.contains_key("Beta/a.md"));
        assert!(checkpoint.files.contains_key("Alpha/b.md"));

        // Sync #3 replays the same changes page and must NOT swap folders back.
        let report = sync_once(&api, dir.path(), "Notes", None).unwrap();
        assert_eq!(report.deleted_remote, 0);
        assert_eq!(report.pulled, 2);
        assert_eq!(fs::read(dir.path().join("Beta/a.md")).unwrap(), b"alpha v2");
        assert_eq!(fs::read(dir.path().join("Alpha/b.md")).unwrap(), b"beta v2");
        assert!(!dir.path().join("Beta/b.md").exists());
        assert!(!dir.path().join("Alpha/a.md").exists());
    }

    #[test]
    fn r2_1_long_conflict_filename_truncates_cleanly_without_spinning() {
        let vault_root = tempfile::tempdir().unwrap();
        let mirror_dir = vault_root.path().join("Drive");
        let api = MockDriveApi::new();
        let root_id = api.find_or_create_root_folder("Notes", None).unwrap();

        // 240-byte ASCII filename (237-byte stem + ".md").
        let long_ascii = format!("{}.md", "a".repeat(237));
        assert_eq!(long_ascii.len(), 240);
        let ascii_id = api.seed_file(&root_id, &long_ascii, b"base");

        // Multi-byte UTF-8 long filename (239 bytes: 59 * 4-byte emoji + ".md").
        let long_utf8 = format!("{}.md", "🦀".repeat(59));
        assert_eq!(long_utf8.len(), 239);
        let utf8_id = api.seed_file(&root_id, &long_utf8, b"base utf8");

        sync_once_with_options(&api, &mirror_dir, "Notes", None, Some(vault_root.path()), None)
            .unwrap();

        fs::write(mirror_dir.join(&long_ascii), b"local ascii").unwrap();
        api.remote_update(&ascii_id, b"remote ascii");
        fs::write(mirror_dir.join(&long_utf8), b"local utf8").unwrap();
        api.remote_update(&utf8_id, b"remote utf8");

        let report = sync_once_with_options(
            &api,
            &mirror_dir,
            "Notes",
            None,
            Some(vault_root.path()),
            None,
        )
        .unwrap();
        assert_eq!(report.conflicts, 2);
        assert_eq!(fs::read(mirror_dir.join(&long_ascii)).unwrap(), b"remote ascii");
        assert_eq!(fs::read(mirror_dir.join(&long_utf8)).unwrap(), b"remote utf8");

        let conflict_names: Vec<String> = fs::read_dir(&mirror_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| name.ends_with(" (conflict).md"))
            .collect();
        assert_eq!(conflict_names.len(), 2);
        for name in &conflict_names {
            assert!(
                name.len() <= MAX_CONFLICT_FILENAME_BYTES,
                "conflict filename {name:?} exceeded byte budget"
            );
            assert!(api.get_file_by_path(&root_id, name).is_some());
        }
        let ascii_conflict = conflict_names.iter().find(|n| n.starts_with('a')).unwrap();
        assert_eq!(fs::read(mirror_dir.join(ascii_conflict)).unwrap(), b"local ascii");
        let utf8_conflict = conflict_names.iter().find(|n| n.starts_with('🦀')).unwrap();
        assert_eq!(fs::read(mirror_dir.join(utf8_conflict)).unwrap(), b"local utf8");
    }

    #[test]
    fn r2_2_leading_space_filename_syncs_and_ineligible_local_file_not_trashed() {
        let dir = tempfile::tempdir().unwrap();
        let api = MockDriveApi::new();
        let root_id = api.find_or_create_root_folder("Notes", None).unwrap();

        // Part A: leading-space note filename syncs cleanly in both directions.
        fs::write(dir.path().join(" meeting.md"), b"agenda v1").unwrap();
        let r1 = sync_once(&api, dir.path(), "Notes", None).unwrap();
        assert_eq!(r1.pushed, 1);
        assert_eq!(r1.deleted_remote, 0);
        let remote_meeting = api.get_file_by_path(&root_id, " meeting.md").unwrap();
        assert_eq!(remote_meeting.content, b"agenda v1");

        // Second sync must not treat ` meeting.md` as missing/deleted.
        let r2 = sync_once(&api, dir.path(), "Notes", None).unwrap();
        assert_eq!(r2.deleted_remote, 0);
        assert!(dir.path().join(" meeting.md").exists());

        api.remote_update(&remote_meeting.item.id, b"agenda v2");
        let r3 = sync_once(&api, dir.path(), "Notes", None).unwrap();
        assert_eq!(r3.pulled, 1);
        assert_eq!(fs::read(dir.path().join(" meeting.md")).unwrap(), b"agenda v2");

        // Part B: an existing local file skipped as ineligible must NOT cause its remote copy to be trashed.
        let hidden_id = api.seed_file(&root_id, ".dot-tracked.md", b"hidden note");
        // Advance Drive change token past `.dot-tracked.md` creation so next sync sees no remote event.
        sync_once(&api, dir.path(), "Notes", None).unwrap();
        fs::write(dir.path().join(".dot-tracked.md"), b"hidden note").unwrap();
        let mut state = load_sync_state(&dir.path().join(STATE_FILE_NAME)).unwrap();
        state.files.insert(
            ".dot-tracked.md".to_string(),
            FileSyncState {
                remote_id: hidden_id.clone(),
                local_sha256: hash_revision(b"hidden note"),
                remote_md5: Some(hash_revision(b"hidden note")),
                remote_modified_time: None,
            },
        );
        save_sync_state(dir.path(), &state).unwrap();

        let r4 = sync_once(&api, dir.path(), "Notes", None).unwrap();
        assert_eq!(r4.deleted_remote, 0);
        assert!(!api.state.lock().unwrap().entries[&hidden_id].item.trashed);

        // Once the local file is actually removed from disk, sync trashes the remote copy.
        fs::remove_file(dir.path().join(".dot-tracked.md")).unwrap();
        let r5 = sync_once(&api, dir.path(), "Notes", None).unwrap();
        assert_eq!(r5.deleted_remote, 1);
        assert!(api.state.lock().unwrap().entries[&hidden_id].item.trashed);

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            fs::write(dir.path().join("sym-note.md"), b"real").unwrap();
            sync_once(&api, dir.path(), "Notes", None).unwrap();
            let sym_id = api.get_file_by_path(&root_id, "sym-note.md").unwrap().item.id;

            let outside = tempfile::tempdir().unwrap();
            let target = outside.path().join("outside.md");
            fs::write(&target, b"outside").unwrap();
            fs::remove_file(dir.path().join("sym-note.md")).unwrap();
            symlink(&target, dir.path().join("sym-note.md")).unwrap();

            let r_sym = sync_once(&api, dir.path(), "Notes", None).unwrap();
            assert_eq!(r_sym.deleted_remote, 0);
            assert!(!api.state.lock().unwrap().entries[&sym_id].item.trashed);
        }
    }
}
