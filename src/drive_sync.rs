//! Cross-platform Google Drive v3 client and 3-way mirror sync engine.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use ureq::Agent;

use crate::store::{hash_revision, is_link};

pub const STATE_FILE_NAME: &str = ".drive-sync-state.json";

const DRIVE_API_BASE: &str = "https://www.googleapis.com/drive/v3";
const DRIVE_UPLOAD_BASE: &str = "https://www.googleapis.com/upload/drive/v3";
const FOLDER_MIME_TYPE: &str = "application/vnd.google-apps.folder";
const FILE_FIELDS: &str = "id,name,parents,mimeType,trashed,md5Checksum,modifiedTime";
const HTTP_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_DOWNLOAD_BYTES: u64 = 64 * 1024 * 1024;
const MAX_RETRY_ATTEMPTS: usize = 4;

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
        }
    }

    fn auth_header(&self) -> String {
        format!("Bearer {}", self.access_token)
    }

    fn execute_with_retry<F>(&self, mut make_request: F) -> io::Result<(u16, Vec<u8>)>
    where
        F: FnMut() -> Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    {
        let mut backoff = Duration::from_millis(500);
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
                    if !raw.trashed && raw.mime_type.as_deref() == Some(FOLDER_MIME_TYPE) {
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

        let create_url = format!("{}/files", self.api_base);
        let payload = serde_json::json!({
            "name": name,
            "mimeType": FOLDER_MIME_TYPE,
        });
        let payload_bytes = serde_json::to_vec(&payload).map_err(io::Error::other)?;
        let (_, body) = self.execute_with_retry(|| {
            self.agent
                .post(&create_url)
                .header("Authorization", &self.auth_header())
                .header("Content-Type", "application/json; charset=UTF-8")
                .query("fields", FILE_FIELDS)
                .send(&payload_bytes)
        })?;
        let created: DriveFileJson = parse_json(&body)?;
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
                } else if change.removed {
                    if let Some(file_id) = change.file_id.filter(|s| !s.is_empty()) {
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
        let url = format!("{}/files", self.api_base);
        let payload = serde_json::json!({
            "name": name,
            "mimeType": FOLDER_MIME_TYPE,
            "parents": [parent_id],
        });
        let payload_bytes = serde_json::to_vec(&payload).map_err(io::Error::other)?;
        let (_, body) = self.execute_with_retry(|| {
            self.agent
                .post(&url)
                .header("Authorization", &self.auth_header())
                .header("Content-Type", "application/json; charset=UTF-8")
                .query("fields", FILE_FIELDS)
                .send(&payload_bytes)
        })?;
        let created: DriveFileJson = parse_json(&body)?;
        Ok(created.into_remote_item())
    }

    fn create_file(&self, parent_id: &str, name: &str, content: &[u8]) -> io::Result<RemoteItem> {
        let boundary = random_boundary()?;
        let metadata = serde_json::json!({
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
        let (_, body) = self.execute_with_retry(|| {
            self.agent
                .post(&url)
                .header("Authorization", &self.auth_header())
                .header("Content-Type", &header_ct)
                .query("uploadType", "multipart")
                .query("fields", FILE_FIELDS)
                .send(&multipart)
        })?;
        let created: DriveFileJson = parse_json(&body)?;
        Ok(created.into_remote_item())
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
    fs::create_dir_all(mirror_dir)?;

    let state_path = mirror_dir.join(STATE_FILE_NAME);
    let mut state = load_sync_state(&state_path)?;

    let hint = folder_id_hint
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| (!state.folder_id.is_empty()).then_some(state.folder_id.as_str()));

    let folder_id = api.find_or_create_root_folder(folder_name, hint)?;
    let is_bootstrap = state.start_page_token.is_none() || state.folder_id != folder_id;

    if state.folder_id != folder_id {
        state = SyncState {
            folder_id: folder_id.clone(),
            ..Default::default()
        };
    }

    let mut local_dirs = BTreeSet::new();
    let mut local_files = BTreeMap::new();
    scan_local_mirror(mirror_dir, "", &mut local_dirs, &mut local_files)?;

    let mut report = DriveSyncReport {
        folder_id: folder_id.clone(),
        ..Default::default()
    };

    if is_bootstrap {
        let start_token = api.get_start_page_token()?;
        let mut remote_folders = BTreeMap::new();
        let mut remote_files = BTreeMap::new();
        collect_remote_tree(
            api,
            &folder_id,
            "",
            &mut remote_folders,
            &mut remote_files,
        )?;

        for rel_dir in remote_folders.keys() {
            fs::create_dir_all(mirror_dir.join(rel_dir))?;
        }
        state.folders = remote_folders;
        state.files.clear();

        let all_paths: BTreeSet<String> = local_files
            .keys()
            .chain(remote_files.keys())
            .cloned()
            .collect();

        for rel_path in all_paths {
            let local = local_files.get(&rel_path);
            let remote = remote_files.get(&rel_path);
            match (local, remote) {
                (None, Some(item)) => {
                    let bytes = api.download_file(&item.id)?;
                    let sha = hash_revision(&bytes);
                    atomic_write(&mirror_dir.join(&rel_path), &bytes)?;
                    state
                        .files
                        .insert(rel_path, FileSyncState::from_remote(sha, item));
                    report.pulled += 1;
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
                    let remote_sha = hash_revision(&remote_bytes);
                    if remote_sha == local_file.sha256 {
                        state
                            .files
                            .insert(rel_path, FileSyncState::from_remote(remote_sha, item));
                    } else {
                        resolve_conflict(
                            api,
                            mirror_dir,
                            &folder_id,
                            &mut state,
                            &local_files,
                            &rel_path,
                            &local_file.bytes,
                            &local_file.sha256,
                            item,
                            &remote_bytes,
                            &remote_sha,
                        )?;
                        report.conflicts += 1;
                    }
                }
                (None, None) => {}
            }
        }

        for rel_dir in &local_dirs {
            ensure_remote_folder(api, &folder_id, &mut state.folders, rel_dir)?;
        }

        state.start_page_token = Some(start_token);
        save_sync_state(&state_path, &state)?;
        return Ok(report);
    }

    let current_token = state
        .start_page_token
        .clone()
        .expect("non-bootstrap sync has start_page_token");
    let (changes, next_token) = api.list_changes(&current_token)?;

    let mut folder_id_to_path: HashMap<String, String> = HashMap::new();
    folder_id_to_path.insert(folder_id.clone(), String::new());
    for (rel_dir, remote_id) in &state.folders {
        folder_id_to_path.insert(remote_id.clone(), rel_dir.clone());
    }

    // Resolve any newly created remote folders (including nested hierarchies) in fixed-point order.
    let mut newly_added_dirs = Vec::new();
    loop {
        let mut progressed = false;
        for item in &changes {
            if !item.is_folder || item.trashed || folder_id_to_path.contains_key(&item.id) {
                continue;
            }
            if !is_safe_segment(&item.name) || item.name.starts_with('.') {
                continue;
            }
            let Some(parent_id) = item.parent_id.as_deref() else {
                continue;
            };
            if let Some(parent_rel) = folder_id_to_path.get(parent_id).cloned() {
                let rel_dir = join_rel_path(&parent_rel, &item.name);
                folder_id_to_path.insert(item.id.clone(), rel_dir.clone());
                state.folders.insert(rel_dir.clone(), item.id.clone());
                newly_added_dirs.push(rel_dir);
                progressed = true;
            }
        }
        if !progressed {
            break;
        }
    }

    for rel_dir in &newly_added_dirs {
        fs::create_dir_all(mirror_dir.join(rel_dir))?;
    }

    // Track remotely trashed folders (or folders moved outside our root subtree).
    let mut trashed_folder_paths = Vec::new();
    for item in &changes {
        if !item.is_folder {
            continue;
        }
        let Some(old_rel) = folder_id_to_path.get(&item.id).cloned() else {
            continue;
        };
        if old_rel.is_empty() {
            continue;
        }
        let moved_outside = item
            .parent_id
            .as_deref()
            .is_some_and(|pid| !folder_id_to_path.contains_key(pid));
        if item.trashed || moved_outside {
            state.folders.remove(&old_rel);
            trashed_folder_paths.push(old_rel);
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
                let new_rel = join_rel_path(parent_dir, &item.name);
                if let Some(old_path) = tracked_id_to_path.get(&item.id).cloned() {
                    if old_path != new_rel {
                        // Remote file was renamed or moved within the synced subtree.
                        if let (Some(old_entry), Some(local_file)) =
                            (state.files.get(&old_path), local_files.get(&old_path))
                        {
                            if local_file.sha256 == old_entry.local_sha256 {
                                let _ = fs::remove_file(mirror_dir.join(&old_path));
                                local_files.remove(&old_path);
                            }
                        }
                        state.files.remove(&old_path);
                        tracked_id_to_path.insert(item.id.clone(), new_rel.clone());
                    }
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
        let prev = state.files.get(&rel_path).cloned();
        let local = local_files.get(&rel_path);
        let remote_event = remote_events.get(&rel_path);

        match (prev, local, remote_event) {
            // Previously synced file: deleted locally, unchanged on remote -> trash remote.
            (Some(entry), None, None) => {
                api.trash_file(&entry.remote_id)?;
                state.files.remove(&rel_path);
                report.deleted_remote += 1;
            }
            // Deleted on both sides -> drop state.
            (Some(_), None, Some(RemoteFileEvent::Trashed)) => {
                state.files.remove(&rel_path);
            }
            // Deleted locally, edited remotely -> pull remote edit.
            (Some(_), None, Some(RemoteFileEvent::Updated(item))) => {
                let bytes = api.download_file(&item.id)?;
                let sha = hash_revision(&bytes);
                atomic_write(&mirror_dir.join(&rel_path), &bytes)?;
                state
                    .files
                    .insert(rel_path, FileSyncState::from_remote(sha, item));
                report.pulled += 1;
            }
            // Previously synced file: trashed remotely.
            (Some(entry), Some(local_file), Some(RemoteFileEvent::Trashed)) => {
                if local_file.sha256 == entry.local_sha256 {
                    match fs::remove_file(mirror_dir.join(&rel_path)) {
                        Ok(()) => {}
                        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                        Err(err) => return Err(err),
                    }
                    state.files.remove(&rel_path);
                    report.deleted_local += 1;
                } else {
                    // Remote deleted while local was edited: re-upload local edit so nothing is lost.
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
                        atomic_write(&mirror_dir.join(&rel_path), &remote_bytes)?;
                        state
                            .files
                            .insert(rel_path, FileSyncState::from_remote(remote_sha, item));
                        report.pulled += 1;
                    }
                    (true, true) if remote_sha == local_file.sha256 => {
                        state
                            .files
                            .insert(rel_path, FileSyncState::from_remote(remote_sha, item));
                    }
                    (true, true) => {
                        resolve_conflict(
                            api,
                            mirror_dir,
                            &folder_id,
                            &mut state,
                            &local_files,
                            &rel_path,
                            &local_file.bytes,
                            &local_file.sha256,
                            item,
                            &remote_bytes,
                            &remote_sha,
                        )?;
                        report.conflicts += 1;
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
                let sha = hash_revision(&bytes);
                atomic_write(&mirror_dir.join(&rel_path), &bytes)?;
                state
                    .files
                    .insert(rel_path, FileSyncState::from_remote(sha, item));
                report.pulled += 1;
            }
            // Both created independently without prior state.
            (None, Some(local_file), Some(RemoteFileEvent::Updated(item))) => {
                let remote_bytes = api.download_file(&item.id)?;
                let remote_sha = hash_revision(&remote_bytes);
                if remote_sha == local_file.sha256 {
                    state
                        .files
                        .insert(rel_path, FileSyncState::from_remote(remote_sha, item));
                } else {
                    resolve_conflict(
                        api,
                        mirror_dir,
                        &folder_id,
                        &mut state,
                        &local_files,
                        &rel_path,
                        &local_file.bytes,
                        &local_file.sha256,
                        item,
                        &remote_bytes,
                        &remote_sha,
                    )?;
                    report.conflicts += 1;
                }
            }
            (None, None, None) | (None, None, Some(RemoteFileEvent::Trashed)) => {}
        }
    }

    // Create any new local subdirectories on remote.
    for rel_dir in &local_dirs {
        ensure_remote_folder(api, &folder_id, &mut state.folders, rel_dir)?;
    }

    // Remove empty local directories whose remote folder was trashed.
    trashed_folder_paths.sort_by_key(|p| std::cmp::Reverse(p.len()));
    for rel_dir in trashed_folder_paths {
        let _ = fs::remove_dir(mirror_dir.join(&rel_dir));
    }

    // Trash remote folders that were deleted locally (and have no remaining tracked files).
    let removed_local_dirs: Vec<String> = state
        .folders
        .keys()
        .filter(|rel_dir| {
            !local_dirs.contains(*rel_dir)
                && !newly_added_dirs.contains(*rel_dir)
                && !has_tracked_descendant(&state.files, rel_dir)
        })
        .cloned()
        .collect();
    let mut removed_sorted = removed_local_dirs;
    removed_sorted.sort_by_key(|p| std::cmp::Reverse(p.len()));
    for rel_dir in removed_sorted {
        if let Some(remote_folder_id) = state.folders.remove(&rel_dir) {
            api.trash_file(&remote_folder_id)?;
        }
    }

    state.start_page_token = Some(next_token);
    save_sync_state(&state_path, &state)?;
    Ok(report)
}

#[allow(clippy::too_many_arguments)]
fn resolve_conflict(
    api: &dyn DriveApi,
    mirror_dir: &Path,
    root_folder_id: &str,
    state: &mut SyncState,
    local_files: &BTreeMap<String, LocalFile>,
    rel_path: &str,
    local_bytes: &[u8],
    local_sha: &str,
    remote_item: &RemoteItem,
    remote_bytes: &[u8],
    remote_sha: &str,
) -> io::Result<()> {
    let conflict_rel = next_conflict_path(rel_path, local_files, &state.files, mirror_dir);
    atomic_write(&mirror_dir.join(&conflict_rel), local_bytes)?;
    atomic_write(&mirror_dir.join(rel_path), remote_bytes)?;

    let uploaded_conflict = upload_new_local_file(
        api,
        root_folder_id,
        &mut state.folders,
        &conflict_rel,
        local_bytes,
    )?;

    state.files.insert(
        rel_path.to_string(),
        FileSyncState::from_remote(remote_sha.to_string(), remote_item),
    );
    state.files.insert(
        conflict_rel,
        FileSyncState::from_remote(local_sha.to_string(), &uploaded_conflict),
    );
    Ok(())
}

fn next_conflict_path(
    rel_path: &str,
    local_files: &BTreeMap<String, LocalFile>,
    state_files: &BTreeMap<String, FileSyncState>,
    mirror_dir: &Path,
) -> String {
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

    for idx in 1u32.. {
        let candidate_name = match (idx, ext) {
            (1, Some(ext)) => format!("{stem} (conflict).{ext}"),
            (n, Some(ext)) => format!("{stem} (conflict {n}).{ext}"),
            (1, None) => format!("{stem} (conflict)"),
            (n, None) => format!("{stem} (conflict {n})"),
        };
        let candidate_rel = join_rel_path(dir, &candidate_name);
        if !local_files.contains_key(&candidate_rel)
            && !state_files.contains_key(&candidate_rel)
            && !mirror_dir.join(&candidate_rel).exists()
        {
            return candidate_rel;
        }
    }
    unreachable!("unbounded counter always finds a free conflict path")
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

fn collect_remote_tree(
    api: &dyn DriveApi,
    folder_id: &str,
    prefix: &str,
    folders: &mut BTreeMap<String, String>,
    files: &mut BTreeMap<String, RemoteItem>,
) -> io::Result<()> {
    let children = api.list_children(folder_id)?;
    for item in children {
        if item.trashed || item.name.starts_with('.') || !is_safe_segment(&item.name) {
            continue;
        }
        let rel = join_rel_path(prefix, &item.name);
        if item.is_folder {
            let child_id = item.id.clone();
            folders.insert(rel.clone(), child_id.clone());
            collect_remote_tree(api, &child_id, &rel, folders, files)?;
        } else if is_valid_note_name(&item.name) {
            files.insert(rel, item);
        }
    }
    Ok(())
}

fn scan_local_mirror(
    root: &Path,
    prefix: &str,
    dirs: &mut BTreeSet<String>,
    files: &mut BTreeMap<String, LocalFile>,
) -> io::Result<()> {
    let current = if prefix.is_empty() {
        root.to_path_buf()
    } else {
        root.join(prefix)
    };
    let entries = match fs::read_dir(&current) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };

    for entry in entries {
        let entry = entry?;
        let name_os = entry.file_name();
        let Some(name) = name_os.to_str() else {
            continue;
        };
        if name.starts_with('.') || !is_safe_segment(name) {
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
            scan_local_mirror(root, &rel, dirs, files)?;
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

fn load_sync_state(path: &Path) -> io::Result<SyncState> {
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

fn save_sync_state(path: &Path, state: &SyncState) -> io::Result<()> {
    let mut json = serde_json::to_vec_pretty(state)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    json.push(b'\n');
    atomic_write(path, &json)
}

fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::Builder::new()
        .prefix(".drive-sync-")
        .suffix(".tmp")
        .tempfile_in(parent)?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|err| err.error)?;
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

fn is_safe_segment(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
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

fn random_boundary() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|err| io::Error::other(format!("OS RNG failed: {err}")))?;
    let mut hex = String::with_capacity(42);
    hex.push_str("notes-");
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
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
            if let Some(hint) = hint_id {
                if let Some(entry) = st.entries.get(hint) {
                    if !entry.item.trashed && entry.item.is_folder {
                        return Ok(hint.to_string());
                    }
                }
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
}
