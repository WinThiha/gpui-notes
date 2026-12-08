//! Note storage for the local vault and optional synced folder.
//! Everything is kept in memory so search and tag filtering are instant.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use sha2::{Digest, Sha256};

pub fn is_private_folder(folder: &str) -> bool {
    folder
        .split('/')
        .next()
        .is_some_and(|name| name.eq_ignore_ascii_case("Private"))
}

pub fn hash_revision(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

pub struct Note {
    pub path: PathBuf,
    /// Folder relative to the root, with `/` separators. Empty for the root.
    pub folder: String,
    pub synced: bool,
    pub title: String,
    pub content: String,
    lower: String,
    pub tags: Vec<String>,
    pub modified: SystemTime,
    pub revision: Arc<[u8]>,
    pub revision_hash: String,
    /// The file uses Windows line endings; they are kept when saving.
    crlf: bool,
}

impl Note {
    pub fn is_private(&self) -> bool {
        is_private_folder(&self.folder)
            || (self.synced && self.folder.split_once('/').is_some_and(|(_, folder)| is_private_folder(folder)))
            || self.tags.iter().any(|tag| tag == "private")
    }

    fn newline(&self) -> &'static [u8] {
        if self.crlf { b"\r\n" } else { b"\n" }
    }

    fn load(root: &Path, canonical_root: &Path, path: PathBuf) -> Option<Note> {
        let (raw, modified) = read_confined(root, canonical_root, &path).ok()?;
        Self::from_raw(root, path, raw, modified)
    }

    fn from_raw(root: &Path, path: PathBuf, raw: Vec<u8>, modified: SystemTime) -> Option<Note> {
        let folder = path
            .parent()
            .and_then(|p| p.strip_prefix(root).ok())
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        let title = path.file_stem()?.to_string_lossy().into_owned();
        let mut note = Note {
            path,
            folder,
            synced: false,
            title,
            content: String::new(),
            lower: String::new(),
            tags: Vec::new(),
            modified,
            revision: Arc::from([]),
            revision_hash: String::new(),
            crlf: false,
        };
        note.set_content(raw);
        Some(note)
    }

    fn set_content(&mut self, raw: Vec<u8>) {
        let text = String::from_utf8_lossy(&raw);
        self.crlf = text.contains("\r\n");
        let content = text.replace("\r\n", "\n");
        self.lower = content.to_lowercase();
        self.tags = extract_tags(&content);
        self.content = content;
        self.revision_hash = hash_revision(&raw);
        self.revision = raw.into();
    }
}

pub struct SearchHit {
    pub index: usize,
    /// The first line that matched, trimmed. Empty when only the title matched.
    pub snippet: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncMount {
    pub name: String,
    pub path: PathBuf,
}

impl SyncMount {
    pub fn new(name: impl Into<String>, path: PathBuf) -> Self {
        Self {
            name: name.into(),
            path,
        }
    }

    pub fn from_path(path: PathBuf) -> Option<Self> {
        let name = path.file_name()?.to_str()?.to_string();
        Some(Self { name, path })
    }
}

pub struct Store {
    pub root: PathBuf,
    pub notes: Vec<Note>,
    pub mounts: Vec<SyncMount>,
}

impl Store {
    pub fn open(root: PathBuf) -> io::Result<Store> {
        Self::open_with_mounts(root, Vec::new())
    }

    pub fn open_with_sync(root: PathBuf, synced_folder: Option<PathBuf>) -> io::Result<Self> {
        let mounts = synced_folder
            .and_then(SyncMount::from_path)
            .into_iter()
            .collect();
        Self::open_with_mounts(root, mounts)
    }

    pub fn open_with_mounts(root: PathBuf, mounts: Vec<SyncMount>) -> io::Result<Self> {
        fs::create_dir_all(&root)?;
        let mut store = Store {
            mounts,
            root,
            notes: Vec::new(),
        };
        store.reload();
        Ok(store)
    }

    /// Re-read every note from disk.
    pub fn reload(&mut self) {
        self.sync_from_disk();
    }

    pub fn scan_disk_snapshot(root: &Path) -> Vec<Note> {
        let Ok(canonical_root) = root.canonicalize() else {
            return Vec::new();
        };
        let mut paths = Vec::new();
        collect_files(root, &mut paths);
        paths.into_iter()
            .filter_map(|path| Note::load(root, &canonical_root, path))
            .collect()
    }

    pub fn apply_disk_snapshot(&mut self, incoming: Vec<Note>) -> bool {
        if self.notes.len() == incoming.len() {
            let previous: BTreeMap<_, _> = self.notes.iter()
                .map(|note| (&note.path, note))
                .collect();
            if incoming.iter().all(|note| previous.get(&note.path).is_some_and(|old| {
                old.modified == note.modified
                    && old.revision == note.revision
                    && old.content == note.content
            })) {
                return false;
            }
        }
        self.notes = incoming;
        self.sort();
        true
    }

    pub fn sync_from_disk(&mut self) -> bool {
        let mut incoming = Self::scan_disk_snapshot(&self.root);
        let active: Vec<SyncMount> = self.active_mounts().into_iter().cloned().collect();
        for mount in &active {
            incoming.extend(Self::scan_disk_snapshot(&mount.path).into_iter().map(|note| {
                self.mount_note(note, &mount.path)
            }));
        }
        self.apply_disk_snapshot(incoming)
    }

    pub fn validate_synced_folder(local: &Path, synced: &Path) -> io::Result<()> {
        let name = synced.file_name().and_then(|name| name.to_str())
            .ok_or_else(|| invalid_input("Choose a named synced folder."))?;
        let candidate = SyncMount::new(name, synced.to_path_buf());
        Self::validate_mount(local, &[], &candidate)
    }

    pub fn validate_mount(local: &Path, existing: &[SyncMount], candidate: &SyncMount) -> io::Result<()> {
        if candidate.name.is_empty() || candidate.name.contains(['/', '\\']) {
            return Err(invalid_input("Choose a named synced folder."));
        }
        normalize_relative(&candidate.name)?;
        let absolute_synced = std::path::absolute(&candidate.path)?;
        for ancestor in absolute_synced.ancestors() {
            if is_link(ancestor, &fs::symlink_metadata(ancestor)?) {
                return Err(invalid_input("The synced folder and its ancestors cannot be symlinks or junctions."));
            }
        }
        let local_identity = path_identity(local)?;
        let synced_identity = path_identity(&candidate.path)?;
        if local_identity.starts_with(&synced_identity) || synced_identity.starts_with(&local_identity) {
            return Err(invalid_input("The synced folder and local notes folder must be separate."));
        }
        for entry in fs::read_dir(local)? {
            let entry = entry?;
            if folder_names_match(&entry.file_name().to_string_lossy(), &candidate.name) {
                return Err(invalid_input("A local item already uses the synced folder's name."));
            }
        }
        for other in existing {
            if folder_names_match(&other.name, &candidate.name) {
                return Err(invalid_input("Another synced folder already uses that name."));
            }
            if let Ok(other_identity) = path_identity(&other.path)
                && (other_identity.starts_with(&synced_identity) || synced_identity.starts_with(&other_identity))
            {
                return Err(invalid_input("Synced folders cannot overlap each other."));
            }
        }
        fs::read_dir(&candidate.path)?;
        Ok(())
    }

    pub fn active_mounts(&self) -> Vec<&SyncMount> {
        let mut active: Vec<&SyncMount> = Vec::new();
        let mut accepted: Vec<SyncMount> = Vec::new();
        for mount in &self.mounts {
            if Self::validate_mount(&self.root, &accepted, mount).is_ok() {
                active.push(mount);
                accepted.push(mount.clone());
            }
        }
        active
    }

    pub fn is_mount_available(&self, path: &Path) -> bool {
        self.active_mounts().iter().any(|mount| mount.path == path)
    }

    pub fn is_active_mount_name(&self, name: &str) -> bool {
        self.active_mounts().iter().any(|mount| folder_names_match(&mount.name, name))
    }

    pub fn mount_for_path(&self, path: &Path) -> Option<&SyncMount> {
        self.mounts.iter().find(|mount| path.starts_with(&mount.path))
    }

    fn root_for(&self, path: &Path) -> io::Result<&Path> {
        if path.starts_with(&self.root) {
            Ok(&self.root)
        } else if let Some((mount_idx, mount)) = self
            .mounts
            .iter()
            .enumerate()
            .find(|(_, mount)| path.starts_with(&mount.path))
        {
            let others: Vec<SyncMount> = self
                .mounts
                .iter()
                .enumerate()
                .filter(|(idx, _)| *idx != mount_idx)
                .map(|(_, m)| m.clone())
                .collect();
            Self::validate_mount(&self.root, &others, mount)?;
            Ok(&mount.path)
        } else {
            Err(invalid_input("Path escapes the notes vault."))
        }
    }

    fn mount_note(&self, mut note: Note, root: &Path) -> Note {
        if root != self.root
            && let Some(mount) = self.mounts.iter().find(|mount| mount.path == root)
        {
            note.synced = true;
            note.folder = if note.folder.is_empty() {
                mount.name.clone()
            } else {
                join_folder(&mount.name, &note.folder)
            };
        }
        note
    }

    pub(crate) fn is_private_destination(&self, folder: &str) -> bool {
        is_private_folder(folder) || folder.split_once('/').is_some_and(|(first, rest)| {
            self.is_active_mount_name(first) && is_private_folder(rest)
        })
    }

    fn virtual_path(&self, relative: &str) -> io::Result<PathBuf> {
        if relative.is_empty() {
            return Ok(self.root.clone());
        }
        let relative = normalize_relative(relative)?;
        let (first, rest) = relative.split_once('/').unwrap_or((&relative, ""));
        if let Some(mount) = self.mounts.iter().find(|mount| folder_names_match(first, &mount.name)) {
            // A local collision keeps the existing local namespace accessible.
            if !self.root.join(&mount.name).exists() {
                if !self.is_mount_available(&mount.path) {
                    return Err(io::Error::new(io::ErrorKind::NotFound, "Synced folder is unavailable."));
                }
                return Ok(if rest.is_empty() { mount.path.clone() } else { mount.path.join(rest) });
            }
        }
        Ok(self.root.join(relative))
    }

    pub fn relative_path(&self, path: &Path) -> Option<String> {
        if let Ok(relative) = path.strip_prefix(&self.root) {
            return normalize_relative(relative.to_str()?).ok();
        }
        for mount in &self.mounts {
            if let Ok(relative) = path.strip_prefix(&mount.path) {
                let relative = normalize_relative(relative.to_str()?).ok()?;
                return Some(join_folder(&mount.name, &relative));
            }
        }
        None
    }

    fn read_note_bytes(&self, path: &Path) -> io::Result<(Vec<u8>, SystemTime)> {
        let root = self.root_for(path)?;
        read_confined(root, &root.canonicalize()?, path)
    }

    pub fn resolve_existing_note_rel(&self, rel: &str) -> io::Result<PathBuf> {
        let rel = normalize_relative(rel)?;
        let path = self.virtual_path(&rel)?;
        if !is_note_file(&path) {
            return Err(invalid_input("Expected a .md or .txt note path."));
        }
        self.check_containment(&path, false)?;
        if !fs::metadata(&path)?.is_file() {
            return Err(invalid_input("Expected a note file."));
        }
        Ok(path)
    }

    pub fn resolve_new_note_rel(&self, folder: &str, title: &str, ext: &str) -> io::Result<PathBuf> {
        let folder = self.resolve_folder_rel(folder)?;
        if title.contains(['/', '\\']) {
            return Err(invalid_input("Expected a single note title."));
        }
        normalize_relative(title)?;
        let ext = ext.strip_prefix('.').unwrap_or(ext);
        if !ext.eq_ignore_ascii_case("md") && !ext.eq_ignore_ascii_case("txt") {
            return Err(invalid_input("Expected a .md or .txt note extension."));
        }
        let path = self.virtual_path(&folder)?.join(format!("{title}.{ext}"));
        self.check_containment(&path, true)?;
        Ok(path)
    }

    pub fn resolve_folder_rel(&self, folder: &str) -> io::Result<String> {
        let folder = if folder.is_empty() { String::new() } else { normalize_relative(folder)? };
        let path = self.virtual_path(&folder)?;
        self.check_containment(&path, true)?;
        match fs::metadata(path) {
            Ok(meta) if !meta.is_dir() => Err(invalid_input("Expected a folder.")),
            Ok(_) => Ok(folder),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(folder),
            Err(err) => Err(err),
        }
    }

    fn check_containment(&self, path: &Path, allow_missing: bool) -> io::Result<PathBuf> {
        let vault = self.root_for(path)?;
        let root = vault.canonicalize()?;
        let mut ancestor = path;
        loop {
            match fs::symlink_metadata(ancestor) {
                Ok(_) => {
                    let canonical = ancestor.canonicalize()?;
                    let rel = canonical.strip_prefix(&root)
                        .map_err(|_| invalid_input("Path escapes the notes vault."))?;
                    if !rel.as_os_str().is_empty() {
                        normalize_relative(&rel.to_string_lossy())?;
                    }
                    if ancestor != path && !fs::metadata(ancestor)?.is_dir() {
                        return Err(invalid_input("Expected a folder."));
                    }
                    for component in ancestor.ancestors().take_while(|p| *p != vault) {
                        if is_link(component, &fs::symlink_metadata(component)?) {
                            return Err(invalid_input("Linked paths are excluded from the notes vault."));
                        }
                    }
                    return Ok(canonical);
                }
                Err(err) if allow_missing && err.kind() == io::ErrorKind::NotFound => {
                    ancestor = ancestor.parent().ok_or(err)?;
                }
                Err(err) => return Err(err),
            }
        }
    }

    fn sort(&mut self) {
        self.notes.sort_by_key(|a| std::cmp::Reverse(a.modified));
    }

    pub fn index_of(&self, path: &Path) -> Option<usize> {
        self.notes.iter().position(|n| n.path == path)
    }

    /// All folders that contain notes (plus their parents), sorted.
    pub fn folders(&self) -> Vec<String> {
        let mut set = std::collections::BTreeSet::new();
        collect_dirs(&self.root, &self.root, &mut set);
        for mount in self.active_mounts() {
            set.insert(mount.name.clone());
            let mut synced = std::collections::BTreeSet::new();
            collect_dirs(&mount.path, &mount.path, &mut synced);
            set.extend(synced.into_iter().map(|folder| join_folder(&mount.name, &folder)));
        }
        set.into_iter().collect()
    }

    /// Every tag with the number of notes using it, sorted by name.
    pub fn tags(&self) -> Vec<(String, usize)> {
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        for note in &self.notes {
            for tag in &note.tags {
                *counts.entry(tag).or_default() += 1;
            }
        }
        counts.into_iter().map(|(t, c)| (t.to_string(), c)).collect()
    }

    pub fn note_count(&self) -> usize {
        self.notes.len()
    }

    /// Full-text search. Every whitespace-separated term must appear in the
    /// title or the content. Title matches come first, then newest first.
    /// `folder` and `tag` narrow the result when set.
    pub fn search(&self, query: &str, folder: Option<&str>, tag: Option<&str>) -> Vec<SearchHit> {
        let terms: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        let mut hits: Vec<(bool, SearchHit)> = Vec::new();
        for (index, note) in self.notes.iter().enumerate() {
            if let Some(folder) = folder {
                let inside = note.folder == folder
                    || note
                        .folder
                        .strip_prefix(folder)
                        .is_some_and(|rest| rest.starts_with('/'));
                if !inside {
                    continue;
                }
            }
            if let Some(tag) = tag
                && !note.tags.iter().any(|t| t == tag)
            {
                continue;
            }
            let title = note.title.to_lowercase();
            if !terms
                .iter()
                .all(|t| title.contains(t) || note.lower.contains(t))
            {
                continue;
            }
            let in_title = !terms.is_empty() && terms.iter().all(|t| title.contains(t));
            let snippet = terms
                .iter()
                .find_map(|t| note.lower.find(t.as_str()))
                .map(|pos| line_at(&note.content, &note.lower, pos))
                .unwrap_or_default();
            hits.push((in_title, SearchHit { index, snippet }));
        }
        // Notes are already newest first; a stable sort keeps that order.
        hits.sort_by_key(|(in_title, _)| !*in_title);
        hits.into_iter().map(|(_, hit)| hit).collect()
    }

    /// Byte range in the note's content of the first place `query` matches,
    /// so the editor can jump to it.
    pub fn match_range(&self, index: usize, query: &str) -> Option<std::ops::Range<usize>> {
        let note = &self.notes[index];
        let (pos, term) = query
            .split_whitespace()
            .map(str::to_lowercase)
            .find_map(|t| note.lower.find(&t).map(|p| (p, t)))?;
        // Lowercasing can change byte lengths, so map through character counts.
        let skip = note.lower[..pos].chars().count();
        let mut bounds = note
            .content
            .char_indices()
            .map(|(i, _)| i)
            .chain(std::iter::once(note.content.len()));
        let start = bounds.nth(skip)?;
        let end = bounds.nth(term.chars().count() - 1)?;
        Some(start..end)
    }

    /// Fuzzy match on note titles for the quick switcher, best match first.
    pub fn fuzzy_titles_all(&self, query: &str) -> Vec<usize> {
        let query = query.trim().to_lowercase();
        let mut scored: Vec<(i32, usize)> = self
            .notes
            .iter()
            .enumerate()
            .filter_map(|(i, n)| fuzzy_score(&query, &n.title.to_lowercase()).map(|s| (s, i)))
            .collect();
        scored.sort_by_key(|a| std::cmp::Reverse(a.0));
        scored.into_iter().map(|(_, i)| i).collect()
    }

    /// Create an empty note. `folder` is relative to the root. Returns its path.
    pub fn create(&mut self, folder: &str, title: &str) -> io::Result<PathBuf> {
        let name = sanitize(title);
        let name = if name.is_empty() { "Untitled".to_string() } else { name };
        let dir = self.virtual_path(folder)?;
        self.check_containment(&dir, true)?;
        fs::create_dir_all(&dir)?;
        let mut path = dir.join(format!("{name}.md"));
        let mut n = 2;
        loop {
            match fs::File::create_new(&path) {
                Ok(_) => break,
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists || path.exists() => {}
                Err(err) => return Err(err),
            }
            path = dir.join(format!("{name} {n}.md"));
            n += 1;
        }
        if let Some(note) = self.load_note(path.clone()) {
            self.notes.insert(0, note);
        }
        Ok(path)
    }

    pub fn create_folder(&mut self, folder: &str) -> io::Result<()> {
        let clean: Vec<String> = folder
            .split(['/', '\\'])
            .enumerate()
            .map(|(index, part)| {
                if index == 0 && self.mounts.iter().any(|mount| folder_names_match(&mount.name, part)) {
                    part.to_string()
                } else {
                    sanitize(part)
                }
            })
            .filter(|p| !p.is_empty())
            .collect();
        if clean.is_empty() {
            return Ok(());
        }
        let dir = self.virtual_path(&clean.join("/"))?;
        self.check_containment(&dir, true)?;
        fs::create_dir_all(dir)
    }

    /// Write new content for a note to disk and update the index.
    pub fn save(&mut self, path: &Path, content: &str) -> io::Result<()> {
        let _lock = self.lock_writes_for(path)?;
        self.check_containment(path, true)?;
        let i = self.index_of(path);
        let raw = encode_content(content, i.is_some_and(|i| self.notes[i].crlf));
        match path.canonicalize() {
            Ok(destination) => {
                let pending = stage_write(&destination, &raw)?;
                replace_staged_file(pending, &destination, || Ok(()))?;
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)?;
                }
                let mut options = fs::OpenOptions::new();
                options.write(true).create_new(true).open(path)?.write_all(&raw)?;
            }
            Err(err) => return Err(err),
        }
        if let Some(i) = i {
            self.update_content(i, raw);
        }
        Ok(())
    }

    pub fn save_checked(&mut self, path: &Path, expected_revision: &[u8], content: &str) -> io::Result<()> {
        let i = self.refresh_note(path)?;
        if self.notes[i].revision.as_ref() != expected_revision {
            return Err(stale_task());
        }
        let raw = encode_content(content, self.notes[i].crlf);
        self.write_checked(i, path, expected_revision, raw)
    }

    pub fn save_checked_hash(&mut self, path: &Path, expected_hash: &str, content: &str) -> io::Result<()> {
        let i = self.refresh_checked_hash(path, Some(expected_hash))?;
        let revision = Arc::clone(&self.notes[i].revision);
        let raw = encode_content(content, self.notes[i].crlf);
        self.write_checked(i, path, &revision, raw)
    }

    pub fn patch_note(&mut self, path: &Path, expected_hash: &str, old_text: &str, new_text: &str) -> io::Result<()> {
        let i = self.refresh_checked_hash(path, Some(expected_hash))?;
        let note = &self.notes[i];
        let old = old_text.replace("\r\n", "\n");
        if old.is_empty() {
            return Err(invalid_input("The patch search text is empty."));
        }
        let start = note.content.find(&old)
            .ok_or_else(|| invalid_input("The patch search text was not found."))?;
        let next = start + old.chars().next().unwrap().len_utf8();
        if note.content[next..].contains(&old) {
            return Err(invalid_input("The patch search text occurs more than once."));
        }
        let revision = Arc::clone(&note.revision);
        let from = original_end_offset(&revision, start).ok_or_else(stale_task)?;
        let to = original_end_offset(&revision, start + old.len()).ok_or_else(stale_task)?;
        let mut raw = revision.to_vec();
        raw.splice(from..to, encode_content(new_text, note.crlf));
        reject_private_content(&String::from_utf8_lossy(&raw))?;
        self.write_checked(i, path, &revision, raw)
    }

    pub fn append_note(&mut self, path: &Path, expected_hash: &str, text: &str) -> io::Result<()> {
        let i = self.refresh_checked_hash(path, Some(expected_hash))?;
        let note = &self.notes[i];
        let revision = Arc::clone(&note.revision);
        if text.is_empty() {
            return Ok(());
        }
        let addition = encode_content(text, note.crlf);
        let mut raw = revision.to_vec();
        if !raw.is_empty() && !raw.ends_with(b"\n") && !addition.starts_with(note.newline()) {
            raw.extend_from_slice(note.newline());
        }
        raw.extend(addition);
        reject_private_content(&String::from_utf8_lossy(&raw))?;
        self.write_checked(i, path, &revision, raw)
    }

    pub fn create_with_content(&mut self, folder: &str, title: &str, ext: &str, content: &str) -> io::Result<PathBuf> {
        let first = self.resolve_new_note_rel(folder, title, ext)?;
        let dir = first.parent().expect("a note has a parent folder").to_path_buf();
        fs::create_dir_all(&dir)?;
        let canonical_dir = self.check_containment(&dir, false)?;
        let mut pending = tempfile::Builder::new().prefix(".notes-").tempfile_in(&canonical_dir)?;
        pending.write_all(content.as_bytes())?;
        pending.as_file().sync_all()?;
        let (_, ext) = stem_and_ext(&first);
        let mut path = first;
        let mut suffix = 2;
        loop {
            let destination = canonical_dir.join(path.file_name().unwrap());
            match pending.persist_noclobber(&destination) {
                Ok(_) => break,
                Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists || destination.is_dir() => {
                    pending = err.file;
                    path = dir.join(format!("{title} {suffix}.{ext}"));
                    suffix += 1;
                }
                Err(err) => return Err(err.error),
            }
        }
        self.add_loaded(path.clone());
        Ok(path)
    }

    fn refresh_checked_hash(&mut self, path: &Path, expected: Option<&str>) -> io::Result<usize> {
        let i = self.refresh_note(path)?;
        if expected.is_some_and(|hash| hash != self.notes[i].revision_hash) {
            return Err(stale_task());
        }
        Ok(i)
    }

    fn refresh_note(&mut self, path: &Path) -> io::Result<usize> {
        let rel = self.relative_path(path).ok_or_else(|| invalid_input("Expected a vault note path."))?;
        let result = self.resolve_existing_note_rel(&rel)
            .and_then(|path| self.read_note_bytes(&path));
        match (result, self.index_of(path)) {
            (Ok((raw, modified)), Some(i)) if self.notes[i].revision.as_ref() == raw => {
                self.notes[i].modified = modified;
                return Ok(i);
            }
            (Ok((raw, _)), Some(i)) => self.update_content(i, raw),
            (Ok((raw, modified)), None) => {
                let root = self.root_for(path)?;
                if let Some(note) = Note::from_raw(root, path.to_path_buf(), raw, modified) {
                    self.notes.push(self.mount_note(note, root));
                }
                self.sort();
            }
            (Err(err), index) => {
                if let Some(i) = index {
                    self.notes.remove(i);
                }
                return Err(if err.kind() == io::ErrorKind::NotFound { stale_task() } else { err });
            }
        }
        self.index_of(path).ok_or_else(stale_task)
    }

    /// Toggle a Markdown preview checkbox (`[ ]` ↔ `[x]`) directly in the note file.
    pub fn toggle_checkbox(
        &mut self,
        path: &Path,
        revision: &[u8],
        marker: Range<usize>,
        checked: bool,
    ) -> io::Result<()> {
        if marker.end.saturating_sub(marker.start) < 3 {
            return Err(stale_task());
        }
        let i = self.index_of(path).ok_or_else(stale_task)?;
        self.check_revision(i, revision)?;
        let open = original_offset(revision, marker.start).ok_or_else(stale_task)?;
        let close = original_offset(revision, marker.end - 1).ok_or_else(stale_task)?;
        if close <= open + 1
            || revision.get(open) != Some(&b'[')
            || revision.get(close) != Some(&b']')
            || !matches!(&revision[open + 1..close], b" " | b"\t" | b"x" | b"X")
        {
            return Err(stale_task());
        }
        let mark = if checked { b'x' } else { b' ' };
        let mut raw = revision.to_vec();
        raw.splice(open + 1..close, [mark]);
        if raw == revision {
            return Ok(());
        }
        self.write_checked(i, path, revision, raw)
    }

    #[cfg(test)]
    fn lock_writes(&self) -> io::Result<fs::File> {
        lock_vault_writes(&self.root)
    }

    fn lock_writes_for(&self, path: &Path) -> io::Result<fs::File> {
        lock_vault_writes(self.root_for(path)?)
    }

    fn lock_writes_for_two(
        &self,
        first: &Path,
        second: &Path,
    ) -> io::Result<(fs::File, Option<fs::File>)> {
        let root_a = self.root_for(first)?;
        let root_b = self.root_for(second)?;
        if root_a == root_b {
            return Ok((lock_vault_writes(root_a)?, None));
        }
        let (lo, hi) = if root_a <= root_b {
            (root_a, root_b)
        } else {
            (root_b, root_a)
        };
        Ok((lock_vault_writes(lo)?, Some(lock_vault_writes(hi)?)))
    }

    fn write_checked(
        &mut self,
        i: usize,
        path: &Path,
        revision: &[u8],
        raw: Vec<u8>,
    ) -> io::Result<()> {
        let _lock = self.lock_writes_for(path)?;
        let destination = self.check_containment(path, false).map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                self.notes.remove(i);
                stale_task()
            } else {
                err
            }
        })?;
        let pending = stage_write(&destination, &raw)?;
        replace_staged_file(pending, &destination, || {
            if self.check_containment(path, false)? != destination {
                return Err(stale_task());
            }
            self.check_revision(i, revision)
        })?;
        self.update_content(i, raw);
        Ok(())
    }

    fn check_revision(&mut self, index: usize, revision: &[u8]) -> io::Result<()> {
        let path = &self.notes[index].path;
        match self.read_note_bytes(path) {
            Ok((raw, _)) => {
                let matches = raw == revision && self.notes[index].revision.as_ref() == revision;
                if raw != self.notes[index].revision.as_ref() {
                    self.update_content(index, raw);
                }
                if matches { Ok(()) } else { Err(stale_task()) }
            }
            Err(err) => {
                self.notes.remove(index);
                Err(if err.kind() == io::ErrorKind::NotFound { stale_task() } else { err })
            }
        }
    }

    fn update_content(&mut self, i: usize, raw: Vec<u8>) {
        let note = &mut self.notes[i];
        note.set_content(raw);
        note.modified = fs::metadata(&note.path)
            .and_then(|meta| meta.modified())
            .unwrap_or_else(|_| SystemTime::now());
        self.sort();
    }

    /// Rename a note's file, keeping its folder and extension. Returns the new path.
    pub fn rename(&mut self, path: &Path, title: &str) -> io::Result<PathBuf> {
        let name = sanitize(title);
        if name.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty title"));
        }
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("md");
        let new_path = path.with_file_name(format!("{name}.{ext}"));
        if new_path == path {
            return Ok(new_path);
        }
        if new_path.exists() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "a note with that name already exists",
            ));
        }
        self.check_containment(path, false)?;
        self.check_containment(&new_path, true)?;
        retry_file_operation(|| fs::rename(path, &new_path))?;
        if let Some(i) = self.index_of(path) {
            self.notes[i].path = new_path.clone();
            self.notes[i].title = name;
        }
        Ok(new_path)
    }

    /// Move a note into the hidden `.trash` folder under the root, so a
    /// delete can be undone by moving the file back.
    pub fn delete(&mut self, path: &Path) -> io::Result<()> {
        let _lock = self.lock_writes_for(path)?;
        self.trash_note(path)
    }

    pub fn delete_checked(&mut self, path: &Path, expected_hash: &str) -> io::Result<()> {
        let _lock = self.lock_writes_for(path)?;
        let i = self.refresh_checked_hash(path, Some(expected_hash))?;
        let revision = Arc::clone(&self.notes[i].revision);
        self.check_revision(i, &revision)?;
        self.trash_note(path)
    }

    fn trash_note(&mut self, path: &Path) -> io::Result<()> {
        self.check_containment(path, false)?;
        let trash = self.root_for(path)?.join(".trash");
        fs::create_dir_all(&trash)?;
        if is_link(&trash, &fs::symlink_metadata(&trash)?) {
            return Err(invalid_input("Trash folder not allowed"));
        }
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let mut target = trash.join(&name);
        let mut n = 2;
        while target.exists() {
            target = trash.join(format!("{n} {name}"));
            n += 1;
        }
        retry_file_operation(|| fs::rename(path, &target))?;
        self.notes.retain(|n| n.path != path);
        Ok(())
    }

    /// Move a note into `folder` (relative to the root, empty for the root).
    /// A name clash gets a number appended; nothing is overwritten.
    pub fn move_note(&mut self, path: &Path, folder: &str) -> io::Result<PathBuf> {
        let dir = self.virtual_path(folder)?;
        let _locks = self.lock_writes_for_two(path, &dir)?;
        self.check_containment(&dir, true)?;
        if path.parent() == Some(dir.as_path()) {
            return Ok(path.to_path_buf());
        }
        fs::create_dir_all(&dir)?;
        let (stem, ext) = stem_and_ext(path);
        let target = unique_file(&dir, &stem, &ext);
        self.check_containment(path, false)?;
        self.check_containment(&target, true)?;
        move_note_file(path, &target)?;
        // Reloading the one note refreshes its path, folder and title.
        self.notes.retain(|note| note.path != path);
        self.add_loaded(target.clone());
        Ok(target)
    }

    /// Copy a note into `folder`. When the name is taken, which is always the
    /// case inside the same folder, the copy is called "<name> copy".
    pub fn copy_note(&mut self, path: &Path, folder: &str) -> io::Result<PathBuf> {
        let dir = self.virtual_path(folder)?;
        self.check_containment(&dir, true)?;
        fs::create_dir_all(&dir)?;
        let (stem, ext) = stem_and_ext(path);
        let mut target = dir.join(format!("{stem}.{ext}"));
        if target.exists() {
            target = unique_file(&dir, &format!("{stem} copy"), &ext);
        }
        self.check_containment(path, false)?;
        self.check_containment(&target, true)?;
        copy_new_file(path, &target)?;
        self.add_loaded(target.clone());
        Ok(target)
    }

    /// Copy external `.md` / `.txt` files into `folder`; originals are left
    /// alone. Files already inside the root are returned as they are. Gives
    /// the note paths and the number of unsupported files that were skipped.
    pub fn import(&mut self, files: &[PathBuf], folder: &str) -> io::Result<(Vec<PathBuf>, usize)> {
        let dir = self.virtual_path(folder)?;
        self.check_containment(&dir, true)?;
        fs::create_dir_all(&dir)?;
        let (mut notes, mut skipped) = (Vec::new(), 0);
        for file in files {
            if !file.is_file() || !is_note_file(file) {
                skipped += 1;
            } else if self.index_of(file).is_some() {
                notes.push(file.clone());
            } else {
                let (stem, ext) = stem_and_ext(file);
                let target = unique_file(&dir, &stem, &ext);
                self.check_containment(&target, true)?;
                copy_new_file(file, &target)?;
                self.add_loaded(target.clone());
                notes.push(target);
            }
        }
        Ok((notes, skipped))
    }

    /// Rename the last segment of `folder`. Returns the new relative path.
    pub fn rename_folder(&mut self, folder: &str, new_name: &str) -> io::Result<String> {
        let name = sanitize(new_name);
        if name.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty name"));
        }
        let parent = folder.rsplit_once('/').map_or("", |(parent, _)| parent);
        let new_folder = join_folder(parent, &name);
        if new_folder == folder {
            return Ok(new_folder);
        }
        // A change of letter case only is the same folder on Windows.
        let (source, target) = self.folder_move_paths(folder, &new_folder)?;
        if !new_folder.eq_ignore_ascii_case(folder) && target.exists() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "a folder with that name already exists",
            ));
        }
        retry_file_operation(|| fs::rename(&source, &target))?;
        self.reload();
        Ok(new_folder)
    }

    /// Move `folder` with its contents into the folder `into` ("" = root).
    /// Returns the folder's new relative path.
    pub fn move_folder(&mut self, folder: &str, into: &str) -> io::Result<String> {
        let name = folder.rsplit('/').next().unwrap_or(folder);
        if into == folder || into.strip_prefix(folder).is_some_and(|r| r.starts_with('/')) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a folder cannot be moved into itself",
            ));
        }
        let new_folder = join_folder(into, name);
        if new_folder == folder {
            return Ok(new_folder);
        }
        let (source, target) = self.folder_move_paths(folder, &new_folder)?;
        if target.exists() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "a folder with that name already exists there",
            ));
        }
        retry_file_operation(|| fs::rename(&source, &target))?;
        self.reload();
        Ok(new_folder)
    }

    /// Move a whole folder into the root's `.trash`, like `delete` does for notes.
    pub fn delete_folder(&mut self, folder: &str) -> io::Result<()> {
        let source = self.virtual_path(folder)?;
        let root = self.root_for(&source)?;
        if source == root {
            return Err(invalid_input("Disconnect the synced folder in Settings."));
        }
        self.check_containment(&source, false)?;
        let trash = root.join(".trash");
        if let Ok(meta) = fs::symlink_metadata(&trash)
            && is_link(&trash, &meta)
        {
            return Err(invalid_input("Trash folder not allowed"));
        }
        fs::create_dir_all(&trash)?;
        let name = folder.rsplit('/').next().unwrap_or(folder);
        let mut target = trash.join(name);
        let mut n = 2;
        while target.exists() {
            target = trash.join(format!("{n} {name}"));
            n += 1;
        }
        retry_file_operation(|| fs::rename(&source, &target))?;
        self.reload();
        Ok(())
    }

    fn folder_move_paths(&self, folder: &str, destination: &str) -> io::Result<(PathBuf, PathBuf)> {
        let source = self.virtual_path(folder)?;
        let target = self.virtual_path(destination)?;
        if source == self.root_for(&source)? || target == self.root_for(&target)? {
            return Err(invalid_input("The synced folder is managed in Settings."));
        }
        self.check_containment(&source, false)?;
        self.check_containment(&target, true)?;
        Ok((source, target))
    }

    fn load_note(&self, path: PathBuf) -> Option<Note> {
        let root = self.root_for(&path).ok()?;
        let canonical_root = root.canonicalize().ok()?;
        Note::load(root, &canonical_root, path).map(|note| self.mount_note(note, root))
    }

    /// Load a freshly written file into the index.
    fn add_loaded(&mut self, path: PathBuf) {
        if let Some(note) = self.load_note(path) {
            self.notes.push(note);
            self.sort();
        }
    }
}

pub const REVISION_CONFLICT_MSG: &str = "The note changed. Review the refreshed note and try again.";

pub fn is_revision_conflict(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::Other && err.to_string() == REVISION_CONFLICT_MSG
}

fn stale_task() -> io::Error {
    io::Error::other(REVISION_CONFLICT_MSG)
}

fn invalid_input(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn normalize_relative(path: &str) -> io::Result<String> {
    let invalid_segment = |part: &str| {
        let stem = part.split('.').next().unwrap_or_default().trim_end().to_ascii_uppercase();
        let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
            || ["COM", "LPT"].iter().any(|prefix| {
                stem.strip_prefix(prefix)
                    .is_some_and(|rest| matches!(rest, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"))
            });
        part.is_empty()
            || part.starts_with('.')
            || part.ends_with([' ', '.'])
            || part.contains([':', '<', '>', '"', '|', '?', '*'])
            || part.chars().any(char::is_control)
            || device
    };
    if path.split(['/', '\\']).any(invalid_segment) {
        return Err(invalid_input("Invalid vault-relative path."));
    }
    Ok(path.replace('\\', "/"))
}

fn encode_content(content: &str, crlf: bool) -> Vec<u8> {
    if crlf {
        content.replace("\r\n", "\n").replace('\n', "\r\n").into_bytes()
    } else {
        content.as_bytes().to_vec()
    }
}

// Translate an editor offset through CRLF normalization and lossy UTF-8 decoding.
fn original_offset(raw: &[u8], mut offset: usize) -> Option<usize> {
    let mut start = 0;
    for chunk in raw.utf8_chunks() {
        for line in chunk.valid().split_inclusive('\n') {
            let len = line.len() - usize::from(line.ends_with("\r\n"));
            if offset < len {
                return Some(start + offset);
            }
            offset -= len;
            start += line.len();
        }
        if !chunk.invalid().is_empty() {
            offset = offset.checked_sub('�'.len_utf8())?;
            start += chunk.invalid().len();
        }
    }
    None
}

// Like `original_offset`, but also maps an exclusive end offset at EOF.
fn original_end_offset(raw: &[u8], mut offset: usize) -> Option<usize> {
    let mut start = 0;
    for chunk in raw.utf8_chunks() {
        for line in chunk.valid().split_inclusive('\n') {
            let len = line.len() - usize::from(line.ends_with("\r\n"));
            if offset < len {
                return Some(start + offset);
            }
            offset -= len;
            start += line.len();
        }
        if !chunk.invalid().is_empty() {
            if offset == 0 {
                return Some(start);
            }
            offset = offset.checked_sub('\u{FFFD}'.len_utf8())?;
            start += chunk.invalid().len();
        }
    }
    (offset == 0).then_some(start)
}

fn stage_write(path: &Path, bytes: &[u8]) -> io::Result<tempfile::TempPath> {
    retry_file_operation(|| stage_write_once(path, bytes))
}

fn stage_write_once(path: &Path, bytes: &[u8]) -> io::Result<tempfile::TempPath> {
    let permissions = fs::metadata(path)?.permissions();
    if permissions.readonly() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "The note is read-only.",
        ));
    }
    let (file, pending) = tempfile::Builder::new()
        .prefix(".notes-")
        .tempfile_in(path.parent().expect("a note has a parent folder"))?
        .into_parts();
    #[cfg(windows)]
    let file = {
        drop(file);
        // On Windows, fs::copy also copies named NTFS streams.
        fs::copy(path, &pending)?;
        fs::OpenOptions::new().write(true).truncate(true).open(&pending)?
    };
    let mut file = file;
    file.write_all(bytes)?;
    file.set_permissions(permissions)?;
    file.sync_all()?;
    Ok(pending)
}

#[cfg(not(windows))]
fn replace_staged_file(
    pending: tempfile::TempPath,
    destination: &Path,
    mut check: impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    check()?;
    pending.persist(destination).map_err(Into::into)
}

#[cfg(windows)]
fn replace_staged_file(
    mut pending: tempfile::TempPath,
    destination: &Path,
    mut check: impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;

    let wide_path = |path: &Path| -> Vec<u16> {
        path.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
    };
    let source = wide_path(&pending);
    let destination = wide_path(destination);
    // TempPath::persist resets Windows attributes before making the same move.
    retry_file_operation(|| {
        check()?;
        // SAFETY: Both paths are NUL-terminated and live through the call.
        if unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), MOVEFILE_REPLACE_EXISTING) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })?;
    pending.disable_cleanup(true);
    Ok(())
}

fn retry_file_operation<T>(mut operation: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    #[cfg(windows)]
    for delay in [50, 100, 150] {
        match operation() {
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied || matches!(err.raw_os_error(), Some(32 | 33)) => {
                std::thread::sleep(std::time::Duration::from_millis(delay));
            }
            result => return result,
        }
    }
    operation()
}

fn stem_and_ext(path: &Path) -> (String, String) {
    let part = |s: Option<&std::ffi::OsStr>| s.unwrap_or_default().to_string_lossy().into_owned();
    (part(path.file_stem()), part(path.extension()))
}

/// `dir/<stem>.<ext>`, or with " 2", " 3"… appended to the stem until unused.
fn unique_file(dir: &Path, stem: &str, ext: &str) -> PathBuf {
    let mut path = dir.join(format!("{stem}.{ext}"));
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("{stem} {n}.{ext}"));
        n += 1;
    }
    path
}

fn join_folder(parent: &str, name: &str) -> String {
    if parent.is_empty() { name.to_string() } else { format!("{parent}/{name}") }
}

fn is_note_file(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()).map(str::to_lowercase).as_deref(),
        Some("md" | "txt")
    )
}

fn is_hidden(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|n| n.to_string_lossy().starts_with('.'))
}

#[doc(hidden)]
pub fn lock_vault_writes(root: &Path) -> io::Result<fs::File> {
    let path = root.join(".notes-write.lock");
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Open the reparse point itself, and prevent renaming the lock while held.
        options.custom_flags(0x0020_0000).share_mode(0x3);
    }
    if fs::symlink_metadata(&path).is_ok_and(|meta| !meta.is_file() || is_link(&path, &meta)) {
        return Err(invalid_input("Invalid vault write lock."));
    }
    let file = options.open(&path)?;
    let root = root.canonicalize()?;
    verify_open_file(&file, &path, &root.join(".notes-write.lock"))?;
    file.lock()?;
    Ok(file)
}

pub fn is_link(_path: &Path, meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
            return false;
        }
        // Query the reparse point without following it or hydrating its contents.
        fs::OpenOptions::new()
            .access_mode(0)
            .share_mode(7)
            .custom_flags(0x0220_0000)
            .open(_path)
            .map_or(true, |file| !is_cloud_placeholder(&file))
    }
    #[cfg(not(windows))]
    meta.file_type().is_symlink()
}

#[cfg(windows)]
fn is_cloud_placeholder(file: &fs::File) -> bool {
    use std::os::windows::io::{AsRawHandle, RawHandle};

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandleEx(
            file: RawHandle, class: i32, buffer: *mut u32, length: u32,
        ) -> i32;
    }

    let mut attribute_tag = [0u32; 2];
    // SAFETY: FileAttributeTagInfo (9) writes two DWORDs into the supplied buffer.
    let ok = unsafe {
        GetFileInformationByHandleEx(file.as_raw_handle(), 9, attribute_tag.as_mut_ptr(), 8)
    };
    // IO_REPARSE_TAG_CLOUD and its numbered variants.
    ok != 0 && attribute_tag[1] & !0x0000_f000 == 0x9000_001a
}

fn folder_names_match(left: &str, right: &str) -> bool {
    if cfg!(windows) { left.to_lowercase() == right.to_lowercase() } else { left == right }
}

fn path_identity(path: &Path) -> io::Result<PathBuf> {
    let path = std::path::absolute(path)?;
    let canonical = match path.canonicalize() {
        Ok(path) => path,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            match (path.parent(), path.file_name()) {
                (Some(parent), Some(name)) => path_identity(parent)?.join(name),
                _ => path,
            }
        }
        Err(err) => return Err(err),
    };
    #[cfg(windows)]
    let canonical = PathBuf::from(canonical.to_string_lossy().to_lowercase());
    Ok(canonical)
}

fn copy_new_file(source: &Path, target: &Path) -> io::Result<()> {
    let bytes = retry_file_operation(|| fs::read(source))?;
    let mut pending = tempfile::Builder::new().prefix(".notes-").tempfile_in(
        target.parent().expect("a note has a parent folder"),
    )?;
    pending.write_all(&bytes)?;
    pending.as_file().set_permissions(fs::metadata(source)?.permissions())?;
    pending.as_file().sync_all()?;
    pending.persist_noclobber(target).map_err(|err| err.error)?;
    Ok(())
}

fn move_note_file(source: &Path, target: &Path) -> io::Result<()> {
    match retry_file_operation(|| fs::rename(source, target)) {
        Err(err) if err.kind() == io::ErrorKind::CrossesDevices => {
            let mut staged = tempfile::Builder::new()
                .prefix(".notes-moving-")
                .suffix(".tmp")
                .tempfile_in(source.parent().expect("a note has a parent folder"))?
                .into_temp_path();
            retry_file_operation(|| fs::rename(source, &staged))?;
            // The staging path now holds the original note. Keep it if rollback fails.
            staged.disable_cleanup(true);
            if let Err(copy_error) = copy_new_file(&staged, target) {
                if let Err(rollback_error) = restore_staged_note(&staged, source) {
                    return Err(io::Error::new(copy_error.kind(), format!(
                        "{copy_error}. Could not restore the original note: {rollback_error}. Original kept at {}.",
                        staged.display(),
                    )));
                }
                return Err(copy_error);
            }
            retry_file_operation(|| fs::remove_file(&staged))
        }
        result => result,
    }
}

#[cfg(windows)]
fn restore_staged_note(staged: &Path, source: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }

    let wide_path = |path: &Path| -> Vec<u16> {
        path.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
    };
    let staged = wide_path(staged);
    let source = wide_path(source);
    retry_file_operation(|| {
        // SAFETY: Both paths are NUL-terminated and live through the call.
        if unsafe { MoveFileExW(staged.as_ptr(), source.as_ptr(), 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })
}

#[cfg(not(windows))]
fn restore_staged_note(staged: &Path, source: &Path) -> io::Result<()> {
    let mut staged = tempfile::TempPath::try_from_path(staged)?;
    staged.disable_cleanup(true);
    staged.persist_noclobber(source).map_err(Into::into)
}

fn confined_note_path(root: &Path, canonical_root: &Path, path: &Path) -> io::Result<PathBuf> {
    let relative = path.strip_prefix(root)
        .map_err(|_| invalid_input("Path escapes the notes vault."))?;
    let mut component_path = root.to_path_buf();
    for component in relative.components() {
        component_path.push(component);
        if is_link(&component_path, &fs::symlink_metadata(&component_path)?) {
            return Err(invalid_input("Linked paths are excluded from the notes vault."));
        }
    }
    let canonical = path.canonicalize()?;
    if !canonical.starts_with(canonical_root) {
        return Err(invalid_input("Path escapes the notes vault."));
    }
    Ok(canonical)
}

fn read_confined(root: &Path, canonical_root: &Path, path: &Path) -> io::Result<(Vec<u8>, SystemTime)> {
    let destination = confined_note_path(root, canonical_root, path)?;
    if !fs::metadata(&destination)?.is_file() {
        return Err(invalid_input("Expected a note file."));
    }
    let mut file = fs::File::open(&destination)?;
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || confined_note_path(root, canonical_root, path)? != destination
    {
        return Err(invalid_input("Note path changed while opening."));
    }
    verify_open_file(&file, path, &destination)?;
    let mut raw = Vec::new();
    file.read_to_end(&mut raw)?;
    Ok((raw, metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH)))
}

#[cfg(windows)]
fn verify_open_file(file: &fs::File, _path: &Path, destination: &Path) -> io::Result<()> {
    use std::os::windows::{ffi::OsStringExt, fs::MetadataExt, io::AsRawHandle};

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFinalPathNameByHandleW(
            file: std::os::windows::io::RawHandle,
            path: *mut u16,
            len: u32,
            flags: u32,
        ) -> u32;
    }

    // SAFETY: The handle is open. A null buffer with length zero queries the size.
    let size = unsafe { GetFinalPathNameByHandleW(file.as_raw_handle(), std::ptr::null_mut(), 0, 0) };
    if size == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut name = vec![0; size as usize];
    // SAFETY: The buffer has space for size UTF-16 code units.
    let len = unsafe { GetFinalPathNameByHandleW(file.as_raw_handle(), name.as_mut_ptr(), size, 0) };
    if len == 0 {
        return Err(io::Error::last_os_error());
    }
    if len >= size
        || (file.metadata()?.file_attributes() & 0x400 != 0 && !is_cloud_placeholder(file))
        || std::ffi::OsString::from_wide(&name[..len as usize]) != destination.as_os_str()
    {
        return Err(invalid_input("Note path changed while opening."));
    }
    Ok(())
}

#[cfg(unix)]
fn verify_open_file(file: &fs::File, path: &Path, destination: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;

    let opened = file.metadata()?;
    let current = fs::symlink_metadata(path)?;
    if is_link(path, &current) || (opened.dev(), opened.ino()) != (current.dev(), current.ino())
        || path.canonicalize()? != destination
    {
        return Err(invalid_input("Note path changed while opening."));
    }
    Ok(())
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else { continue };
        if is_hidden(&path) || is_link(&path, &meta) {
            continue;
        }
        if meta.is_dir() {
            collect_files(&path, out);
        } else if meta.is_file() && is_note_file(&path) {
            out.push(path);
        }
    }
}

fn collect_dirs(root: &Path, dir: &Path, out: &mut std::collections::BTreeSet<String>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if !is_hidden(&path) && fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir() && !is_link(&path, &meta)) {
            if let Ok(rel) = path.strip_prefix(root) {
                out.insert(rel.to_string_lossy().replace('\\', "/"));
            }
            collect_dirs(root, &path, out);
        }
    }
}

/// Remove characters Windows does not allow in file names.
fn sanitize(name: &str) -> String {
    name.chars()
        .filter(|c| !matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') && !c.is_control())
        .collect::<String>()
        .trim()
        .trim_end_matches('.')
        .to_string()
}

pub(crate) fn has_private_tag(content: &str) -> bool {
    extract_tags(content).iter().any(|tag| tag == "private")
}

pub(crate) fn reject_private_content(content: &str) -> io::Result<()> {
    if has_private_tag(content) {
        return Err(invalid_input("Notes cannot be marked #private via MCP"));
    }
    Ok(())
}

/// `#tag` words: `#` at the start of a word, followed by letters, digits,
/// `_`, `-` or `/`, containing at least one letter. Returned lowercase.
fn extract_tags(content: &str) -> Vec<String> {
    let mut tags = Vec::new();
    let mut prev_is_space = true;
    for (i, c) in content.char_indices() {
        if c == '#' && prev_is_space {
            let rest = &content[i + 1..];
            let end = rest
                .find(|ch: char| !(ch.is_alphanumeric() || matches!(ch, '_' | '-' | '/')))
                .unwrap_or(rest.len());
            let tag = &rest[..end];
            if tag.chars().any(char::is_alphabetic) {
                let tag = tag.to_lowercase();
                if !tags.contains(&tag) {
                    tags.push(tag);
                }
            }
        }
        prev_is_space = c.is_whitespace();
    }
    tags.sort();
    tags
}

/// The line of `content` around byte offset `pos` of its lowercase form.
fn line_at(content: &str, lower: &str, pos: usize) -> String {
    // Lowercasing can change byte lengths, so locate the line by its number.
    let line_no = lower[..pos].matches('\n').count();
    let line = content.lines().nth(line_no).unwrap_or("").trim();
    line.chars().take(160).collect()
}

/// Subsequence match. Higher is better; `None` when `query` does not match.
fn fuzzy_score(query: &str, text: &str) -> Option<i32> {
    if query.is_empty() {
        return Some(0);
    }
    let mut score = 0;
    let mut last: Option<usize> = None;
    let mut chars = text.chars().enumerate();
    for q in query.chars().filter(|c| !c.is_whitespace()) {
        let (i, _) = chars.by_ref().find(|(_, c)| *c == q)?;
        score += match last {
            Some(l) if i == l + 1 => 5,
            _ => 1,
        };
        if i == 0 {
            score += 3;
        }
        last = Some(i);
    }
    if text.contains(query) {
        score += 20;
    }
    Some(score - text.chars().count() as i32 / 8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_snapshot_tracks_changes_and_ignores_write_lock() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("Note.md");
        fs::write(&path, "public")?;
        let mut store = Store::open(dir.path().to_path_buf())?;
        let _lock = store.lock_writes()?;
        assert!(!store.apply_disk_snapshot(Store::scan_disk_snapshot(dir.path())));

        fs::OpenOptions::new().write(true).open(&path)?.set_modified(SystemTime::UNIX_EPOCH)?;
        assert!(store.sync_from_disk());
        fs::write(&path, "#private")?;
        assert!(store.apply_disk_snapshot(Store::scan_disk_snapshot(dir.path())));
        assert!(store.notes[0].is_private());
        fs::remove_file(&path)?;
        assert!(store.sync_from_disk());
        assert!(store.notes.is_empty());
        Ok(())
    }

    #[test]
    fn opened_file_must_match_the_confined_path() -> io::Result<()> {
        let vault = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        let path = vault.path().join("Note.md");
        let outside_path = outside.path().join("Note.md");
        fs::write(&path, "public")?;
        fs::write(&outside_path, "outside the vault")?;
        let destination = confined_note_path(vault.path(), &vault.path().canonicalize()?, &path)?;
        let opened = fs::File::open(outside_path)?;
        assert!(verify_open_file(&opened, &path, &destination).is_err());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn disk_snapshot_drops_unreadable_notes() -> io::Result<()> {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("Note.md");
        fs::write(&path, "public")?;
        let mut store = Store::open(dir.path().to_path_buf())?;
        let mut writer = fs::OpenOptions::new().write(true).truncate(true).share_mode(0).open(&path)?;
        writer.write_all(b"#private")?;
        assert!(store.sync_from_disk());
        assert!(store.notes.is_empty());
        drop(writer);
        assert!(store.sync_from_disk());
        assert!(store.notes[0].is_private());
        Ok(())
    }

    #[test]
    fn checked_writes_and_deletes_share_the_vault_lock() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("Note.md");
        let original = b"starting revision";
        fs::write(&path, original)?;
        let mut writer = Store::open(dir.path().to_path_buf())?;
        let mut deleter = Store::open(dir.path().to_path_buf())?;
        let gate = std::sync::Barrier::new(2);
        let (write, delete) = std::thread::scope(|scope| {
            let thread = scope.spawn(|| {
                gate.wait();
                deleter.delete_checked(&path, &hash_revision(original))
            });
            gate.wait();
            let write = writer.save_checked(&path, original, "new revision");
            (write, thread.join().unwrap())
        });
        match (write, delete) {
            (Ok(()), Err(err)) if is_revision_conflict(&err) => {
                assert_eq!(fs::read(&path)?, b"new revision");
            }
            (Err(err), Ok(())) if is_revision_conflict(&err) => {
                assert!(!path.exists());
                assert_eq!(fs::read(dir.path().join(".trash/Note.md"))?, original);
            }
            result => panic!("Expected one successful mutation and one revision conflict: {result:?}"),
        }
        Ok(())
    }

    #[test]
    fn confines_relative_paths_and_detects_private_notes() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::open(dir.path().to_path_buf())?;
        for path in ["", "../x.md", r"C:\x.md", r"\\host\x.md", ".trash/x.md", ".hidden/x.md", "bad.exe", "a\0.md"] {
            assert!(store.resolve_existing_note_rel(path).is_err(), "{path:?}");
        }
        assert!(store.resolve_folder_rel("nested/../other").is_err());
        assert!(store.resolve_new_note_rel("", "x", "exe").is_err());
        let private = store.create_with_content("pRiVaTe/Nested", "Name", ".txt", "plain")?;
        let tagged = store.create_with_content("", "Name", "md", "text #Private")?;
        let public = store.create_with_content("Public/Private", "Name", "txt", "#private-work")?;
        let duplicate = store.create_with_content("", "Name", "md", "second")?;
        assert_eq!(store.relative_path(&duplicate).as_deref(), Some("Name 2.md"));
        assert_eq!(store.resolve_existing_note_rel("pRiVaTe/Nested/Name.txt")?, private);
        assert!(store.notes[store.index_of(&private).unwrap()].is_private());
        assert!(store.notes[store.index_of(&tagged).unwrap()].is_private());
        assert!(!store.notes[store.index_of(&public).unwrap()].is_private());
        Ok(())
    }

    #[test]
    fn checked_saves_refresh_stale_revisions_and_preserve_crlf() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::open(dir.path().to_path_buf())?;
        let path = store.create_with_content("", "Note", "md", "old\r\n")?;
        let old = b"old\r\n";
        store.save_checked(&path, old, "one\r\ntwo\n")?;
        assert_eq!(fs::read(&path)?, b"one\r\ntwo\r\n");
        let hash = hash_revision(b"one\r\ntwo\r\n");
        store.save_checked_hash(&path, &hash, "three\n")?;
        assert_eq!(fs::read(&path)?, b"three\r\n");
        assert!(is_revision_conflict(&store.save_checked_hash(&path, &hash, "stale").unwrap_err()));
        fs::write(&path, "external\r\n")?;
        assert!(is_revision_conflict(&store.save_checked(&path, old, "stale").unwrap_err()));
        assert_eq!(store.notes[store.index_of(&path).unwrap()].revision_hash, hash_revision(b"external\r\n"));
        assert_eq!(fs::read(&path)?, b"external\r\n");
        Ok(())
    }

    #[test]
    fn patches_unique_matches_and_appends_with_separation() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::open(dir.path().to_path_buf())?;
        let path = store.create_with_content("", "Note", "md", "first\r\nsecond\r\naaa")?;
        let hash = hash_revision(&fs::read(&path)?);
        assert!(store.patch_note(&path, &hash, "missing", "no").is_err());
        assert!(store.patch_note(&path, &hash, "aa", "no").is_err());
        store.patch_note(&path, &hash, "first\nsecond", "new\ntext")?;
        assert_eq!(fs::read(&path)?, b"new\r\ntext\r\naaa");
        store.append_note(&path, &hash_revision(&fs::read(&path)?), "last\n")?;
        assert_eq!(fs::read(&path)?, b"new\r\ntext\r\naaa\r\nlast\r\n");
        Ok(())
    }

    #[test]
    fn sync_detects_disk_additions_byte_changes_and_removals() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::open(dir.path().to_path_buf())?;
        let path = dir.path().join("note.md");
        assert!(!store.sync_from_disk());
        fs::write(&path, "same\n")?;
        assert!(store.sync_from_disk());
        assert!(!store.sync_from_disk());
        fs::write(&path, "same\r\n")?;
        assert!(store.sync_from_disk());
        assert_eq!(store.notes[0].revision_hash, hash_revision(b"same\r\n"));
        fs::remove_file(&path)?;
        assert!(store.sync_from_disk());
        assert!(store.notes.is_empty());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn rejects_junctions_outside_the_vault_for_reading_and_creation() -> io::Result<()> {
        let vault = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        fs::write(outside.path().join("outside.md"), "outside")?;
        let junction = vault.path().join("junction");
        let output = std::process::Command::new("cmd.exe")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(outside.path())
            .output()?;
        assert!(output.status.success(), "{output:?}");
        let store = Store::open(vault.path().to_path_buf())?;
        assert!(store.notes.is_empty());
        assert!(store.resolve_existing_note_rel("junction/outside.md").is_err());
        assert!(store.resolve_folder_rel("junction/missing").is_err());
        assert!(store.resolve_new_note_rel("junction/missing", "new", "md").is_err());
        Ok(())
    }

    #[test]
    fn includes_all_folders_and_searches_notes() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::open(dir.path().to_owned())?;
        let note = store.create("TasksArchive", "Regular")?;
        let task_list = store.create("tAsKs/Work", "Project")?;
        let inbox = store.create("tAsKs", "iNbOx")?;
        store.save(&note, "shared #notes\n- [ ] regular task")?;
        store.save(&inbox, "shared #tasks")?;
        store.save(&task_list, "shared #tasks\n- [ ] project task")?;
        assert_eq!(store.notes.len(), 3);
        assert_eq!(store.note_count(), 3);
        assert_eq!(store.folders(), ["TasksArchive", "tAsKs", "tAsKs/Work"]);
        assert_eq!(
            store.tags(),
            [("notes".to_owned(), 1), ("tasks".to_owned(), 2)]
        );
        assert_eq!(store.search("shared", None, None).len(), 3);
        assert_eq!(store.search("shared", Some("tAsKs"), None).len(), 2);
        assert_eq!(
            store.fuzzy_titles_all("proj"),
            [store.index_of(&task_list).unwrap()]
        );
        Ok(())
    }

    #[test]
    fn toggles_checkboxes_with_lf_crlf_and_rejects_stale_revision() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        // CRLF note
        let crlf_path = dir.path().join("Crlf.md");
        fs::write(&crlf_path, "Header\r\n\r\n- [ ] Café\r\n- [X] Done\r\n")?;
        // LF note
        let lf_path = dir.path().join("Lf.md");
        fs::write(&lf_path, "Title\n- [ ] Item\n- [\t] Tabbed\n")?;

        let mut store = Store::open(dir.path().to_owned())?;

        // Toggle CRLF unchecked -> checked
        let crlf_note = &store.notes[store.index_of(&crlf_path).unwrap()];
        let stale_rev = Arc::clone(&crlf_note.revision);
        let first_start = crlf_note.content.find("[ ]").unwrap();
        let first_marker = first_start..first_start + 3;
        store.toggle_checkbox(&crlf_path, &stale_rev, first_marker.clone(), true)?;
        assert_eq!(
            fs::read(&crlf_path)?,
            b"Header\r\n\r\n- [x] Caf\xc3\xa9\r\n- [X] Done\r\n"
        );

        // Stale revision must be rejected.
        let err = store
            .toggle_checkbox(&crlf_path, &stale_rev, first_marker.clone(), false)
            .unwrap_err();
        assert!(is_revision_conflict(&err));

        // Toggle uppercase [X] -> [ ]
        let crlf_note = &store.notes[store.index_of(&crlf_path).unwrap()];
        let rev2 = Arc::clone(&crlf_note.revision);
        let second_start = crlf_note.content.find("[X]").unwrap();
        store.toggle_checkbox(&crlf_path, &rev2, second_start..second_start + 3, false)?;
        assert_eq!(
            fs::read(&crlf_path)?,
            b"Header\r\n\r\n- [x] Caf\xc3\xa9\r\n- [ ] Done\r\n"
        );

        // Invalid marker range must be rejected.
        let crlf_note = &store.notes[store.index_of(&crlf_path).unwrap()];
        let rev3 = Arc::clone(&crlf_note.revision);
        assert!(store.toggle_checkbox(&crlf_path, &rev3, 0..3, true).is_err());

        // Toggle LF unchecked -> checked -> unchecked
        let lf_note = &store.notes[store.index_of(&lf_path).unwrap()];
        let lf_rev = Arc::clone(&lf_note.revision);
        let lf_start = lf_note.content.find("[ ]").unwrap();
        store.toggle_checkbox(&lf_path, &lf_rev, lf_start..lf_start + 3, true)?;
        assert_eq!(fs::read(&lf_path)?, b"Title\n- [x] Item\n- [\t] Tabbed\n");

        let lf_rev2 = Arc::clone(&store.notes[store.index_of(&lf_path).unwrap()].revision);
        store.toggle_checkbox(&lf_path, &lf_rev2, lf_start..lf_start + 3, false)?;
        assert_eq!(fs::read(&lf_path)?, b"Title\n- [ ] Item\n- [\t] Tabbed\n");

        // Toggle GFM tab checkbox [\t] -> [x]
        let lf_note = &store.notes[store.index_of(&lf_path).unwrap()];
        let lf_rev3 = Arc::clone(&lf_note.revision);
        let tab_start = lf_note.content.find("[\t]").unwrap();
        store.toggle_checkbox(&lf_path, &lf_rev3, tab_start..tab_start + 3, true)?;
        assert_eq!(fs::read(&lf_path)?, b"Title\n- [ ] Item\n- [x] Tabbed\n");
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn opens_and_saves_notes_when_vault_root_is_a_junction() -> io::Result<()> {
        let parent = tempfile::tempdir()?;
        let real_root = parent.path().join("real-vault");
        let linked_root = parent.path().join("linked-vault");
        let outside = parent.path().join("outside");
        fs::create_dir_all(&real_root)?;
        fs::create_dir_all(&outside)?;
        fs::write(real_root.join("Hello.md"), "hello")?;
        fs::write(outside.join("Escape.md"), "outside")?;

        let status = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &linked_root.to_string_lossy(),
                &real_root.to_string_lossy(),
            ])
            .status()?;
        assert!(status.success(), "mklink /J failed");

        let inner_link = real_root.join("inner-escape");
        let status = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &inner_link.to_string_lossy(),
                &outside.to_string_lossy(),
            ])
            .status()?;
        assert!(status.success(), "inner mklink /J failed");

        let mut store = Store::open(linked_root.clone())?;
        assert_eq!(store.notes.len(), 1);
        assert_eq!(store.notes[0].title, "Hello");

        let note_path = linked_root.join("Hello.md");
        let rev = store.notes[0].revision_hash.clone();
        store.save_checked_hash(&note_path, &rev, "updated")?;
        assert_eq!(fs::read_to_string(real_root.join("Hello.md"))?, "updated");
        assert!(store.resolve_existing_note_rel("inner-escape/Escape.md").is_err());

        let _ = fs::remove_dir(&inner_link);
        let _ = fs::remove_dir(&linked_root);
        Ok(())
    }

    #[test]
    fn open_with_mounts_supports_two_mounts_simultaneously() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let local = root.path().join("local");
        let synced = root.path().join("synced");
        let drive = root.path().join("drive-mirror");
        fs::create_dir_all(&local)?;
        fs::create_dir_all(&synced)?;
        fs::create_dir_all(drive.join("Work"))?;

        let local_note = local.join("Local.md");
        let synced_note = synced.join("Synced.md");
        let drive_note = drive.join("Work").join("Plan.md");
        fs::write(&local_note, "local")?;
        fs::write(&synced_note, "synced")?;
        fs::write(&drive_note, "drive")?;

        let mut store = Store::open_with_mounts(
            local.clone(),
            vec![
                SyncMount::new("Synced", synced.clone()),
                SyncMount::new("gpui-notes", drive.clone()),
            ],
        )?;

        assert_eq!(store.active_mounts().len(), 2);
        assert_eq!(store.notes.len(), 3);

        let local_entry = &store.notes[store.index_of(&local_note).unwrap()];
        assert!(!local_entry.synced);
        assert_eq!(local_entry.folder, "");

        let synced_entry = &store.notes[store.index_of(&synced_note).unwrap()];
        assert!(synced_entry.synced);
        assert_eq!(synced_entry.folder, "Synced");

        let drive_entry = &store.notes[store.index_of(&drive_note).unwrap()];
        assert!(drive_entry.synced);
        assert_eq!(drive_entry.folder, "gpui-notes/Work");

        assert_eq!(store.folders(), ["Synced", "gpui-notes", "gpui-notes/Work"]);

        let created_synced = store.create_with_content("Synced", "NewSynced", "md", "hello")?;
        let created_drive = store.create_with_content("gpui-notes/Work", "NewDrive", "md", "world")?;
        assert_eq!(created_synced, synced.join("NewSynced.md"));
        assert_eq!(created_drive, drive.join("Work").join("NewDrive.md"));
        Ok(())
    }

    #[test]
    fn validate_mount_rejects_duplicate_names_and_pairwise_overlap() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let local = root.path().join("local");
        let mount_a = root.path().join("mount-a");
        let mount_a_sub = mount_a.join("nested");
        let mount_b = root.path().join("mount-b");
        fs::create_dir_all(&local)?;
        fs::create_dir_all(&mount_a_sub)?;
        fs::create_dir_all(&mount_b)?;

        let existing = vec![SyncMount::new("Shared", mount_a.clone())];

        assert!(Store::validate_mount(&local, &existing, &SyncMount::new("Shared", mount_b.clone())).is_err());
        assert!(Store::validate_mount(&local, &existing, &SyncMount::new("Other", mount_a.clone())).is_err());
        assert!(Store::validate_mount(&local, &existing, &SyncMount::new("Child", mount_a_sub.clone())).is_err());

        let child_existing = vec![SyncMount::new("Child", mount_a_sub)];
        assert!(Store::validate_mount(&local, &child_existing, &SyncMount::new("Parent", mount_a)).is_err());

        assert!(Store::validate_mount(&local, &existing, &SyncMount::new("gpui-notes", mount_b)).is_ok());
        Ok(())
    }

    #[test]
    fn validate_mount_and_active_mounts_reject_identical_duplicate_mount() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let local = root.path().join("local");
        let shared = root.path().join("Shared");
        fs::create_dir_all(&local)?;
        fs::create_dir_all(&shared)?;

        let mount = SyncMount::new("Shared", shared.clone());
        let existing = vec![mount.clone()];
        assert!(Store::validate_mount(&local, &existing, &mount).is_err());

        let store = Store::open_with_mounts(local, vec![mount.clone(), mount])?;
        assert_eq!(store.active_mounts().len(), 1);
        assert!(store.root_for(&shared.join("Note.md")).is_err());
        Ok(())
    }

    #[test]
    fn private_subfolder_detected_inside_second_mount() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let local = root.path().join("local");
        let mount1 = root.path().join("synced");
        let mount2 = root.path().join("drive-mirror");
        fs::create_dir_all(&local)?;
        fs::create_dir_all(mount1.join("pRiVaTe").join("Nested"))?;
        fs::create_dir_all(mount2.join("Private").join("Nested"))?;
        fs::create_dir_all(mount2.join("Public"))?;

        let secret = mount2.join("Private").join("Secret.md");
        let deep = mount2.join("Private").join("Nested").join("Deep.md");
        let mixed = mount1.join("pRiVaTe").join("Nested").join("Mixed.md");
        let open = mount2.join("Public").join("Open.md");
        fs::write(&secret, "secret")?;
        fs::write(&deep, "deep secret")?;
        fs::write(&mixed, "mixed case secret")?;
        fs::write(&open, "public")?;

        let store = Store::open_with_mounts(
            local,
            vec![
                SyncMount::new("Synced", mount1),
                SyncMount::new("gpui-notes", mount2),
            ],
        )?;

        assert!(store.notes[store.index_of(&secret).unwrap()].is_private());
        assert!(store.notes[store.index_of(&deep).unwrap()].is_private());
        assert!(store.notes[store.index_of(&mixed).unwrap()].is_private());
        assert!(!store.notes[store.index_of(&open).unwrap()].is_private());
        assert!(store.is_private_destination("gpui-notes/Private"));
        assert!(store.is_private_destination("gpui-notes/pRiVaTe/Nested"));
        assert!(!store.is_private_destination("gpui-notes/Public"));
        Ok(())
    }

    #[test]
    fn virtual_path_and_relative_path_round_trip_across_mounts() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let local = root.path().join("local");
        let mount1 = root.path().join("synced");
        let mount2 = root.path().join("drive-mirror");
        fs::create_dir_all(&local)?;
        fs::create_dir_all(&mount1)?;
        fs::create_dir_all(&mount2)?;

        let mut store = Store::open_with_mounts(
            local.clone(),
            vec![
                SyncMount::new("Synced", mount1.clone()),
                SyncMount::new("gpui-notes", mount2.clone()),
            ],
        )?;

        assert_eq!(store.virtual_path("Synced")?, mount1);
        assert_eq!(store.virtual_path("gpui-notes")?, mount2);

        let local_rel = "Notes/Local.md";
        let local_virt = store.virtual_path(local_rel)?;
        assert_eq!(local_virt, local.join("Notes/Local.md"));
        assert_eq!(store.relative_path(&local_virt).as_deref(), Some(local_rel));

        let synced_rel = "Synced/Sub/One.md";
        let synced_virt = store.virtual_path(synced_rel)?;
        assert_eq!(synced_virt, mount1.join("Sub/One.md"));
        assert_eq!(store.relative_path(&synced_virt).as_deref(), Some(synced_rel));

        let drive_rel = "gpui-notes/Projects/Two.md";
        let drive_virt = store.virtual_path(drive_rel)?;
        assert_eq!(drive_virt, mount2.join("Projects/Two.md"));
        assert_eq!(store.relative_path(&drive_virt).as_deref(), Some(drive_rel));

        let one = store.create_with_content("Synced/Sub", "One", "md", "one")?;
        let two = store.create_with_content("gpui-notes/Projects", "Two", "md", "two")?;
        assert_eq!(store.relative_path(&one).as_deref(), Some(synced_rel));
        assert_eq!(store.relative_path(&two).as_deref(), Some(drive_rel));
        assert_eq!(store.resolve_existing_note_rel(synced_rel)?, one);
        assert_eq!(store.resolve_existing_note_rel(drive_rel)?, two);
        Ok(())
    }
}
