//! Note storage for the local vault and optional synced folder.
//! Everything is kept in memory so search and tag filtering are instant.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use markdown::{ParseOptions, mdast::Node, to_mdast};
use sha2::{Digest, Sha256};

use crate::tasks::{self, NoteTask, SimpleDate, TaskStatus};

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
    pub tasks: Vec<NoteTask>,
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
            tasks: Vec::new(),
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
        self.tasks = tasks::index(&content);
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

pub struct Store {
    pub root: PathBuf,
    pub notes: Vec<Note>,
    pub synced_folder: Option<PathBuf>,
}

impl Store {
    pub fn open(root: PathBuf) -> io::Result<Store> {
        Self::open_with_sync(root, None)
    }

    pub fn open_with_sync(root: PathBuf, synced_folder: Option<PathBuf>) -> io::Result<Self> {
        fs::create_dir_all(&root)?;
        let mut store = Store {
            synced_folder,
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
        if let Some(root) = self.active_synced_root() {
            incoming.extend(Self::scan_disk_snapshot(root).into_iter().map(|note| {
                self.mount_note(note, root)
            }));
        }
        self.apply_disk_snapshot(incoming)
    }

    pub fn validate_synced_folder(local: &Path, synced: &Path) -> io::Result<()> {
        let absolute_synced = std::path::absolute(synced)?;
        for ancestor in absolute_synced.ancestors() {
            if is_link(ancestor, &fs::symlink_metadata(ancestor)?) {
                return Err(invalid_input("The synced folder and its ancestors cannot be symlinks or junctions."));
            }
        }
        let local_identity = path_identity(local)?;
        let synced_identity = path_identity(synced)?;
        if local_identity.starts_with(&synced_identity) || synced_identity.starts_with(&local_identity) {
            return Err(invalid_input("The synced folder and local notes folder must be separate."));
        }
        let name = synced.file_name().and_then(|name| name.to_str())
            .ok_or_else(|| invalid_input("Choose a named synced folder."))?;
        normalize_relative(name)?;
        for entry in fs::read_dir(local)? {
            let entry = entry?;
            if folder_names_match(&entry.file_name().to_string_lossy(), name) {
                return Err(invalid_input("A local item already uses the synced folder's name."));
            }
        }
        fs::read_dir(synced)?;
        Ok(())
    }

    pub fn synced_name(&self) -> Option<&str> {
        self.synced_folder.as_deref()?.file_name()?.to_str()
    }

    pub fn active_synced_root(&self) -> Option<&Path> {
        let synced = self.synced_folder.as_deref()?;
        Self::validate_synced_folder(&self.root, synced).ok()?;
        Some(synced)
    }

    fn root_for(&self, path: &Path) -> io::Result<&Path> {
        if path.starts_with(&self.root) {
            Ok(&self.root)
        } else if let Some(synced) = self.synced_folder.as_deref().filter(|root| path.starts_with(root)) {
            Self::validate_synced_folder(&self.root, synced)?;
            Ok(synced)
        } else {
            Err(invalid_input("Path escapes the notes vault."))
        }
    }

    fn mount_note(&self, mut note: Note, root: &Path) -> Note {
        if root != self.root && self.synced_folder.as_deref() == Some(root) {
            note.synced = true;
            let name = self.synced_name().unwrap_or_default();
            note.folder = if note.folder.is_empty() { name.to_string() } else { join_folder(name, &note.folder) };
        }
        note
    }

    pub(crate) fn is_private_destination(&self, folder: &str) -> bool {
        is_private_folder(folder) || folder.split_once('/').is_some_and(|(first, rest)| {
            self.synced_name().is_some_and(|name| folder_names_match(name, first))
                && self.active_synced_root().is_some()
                && is_private_folder(rest)
        })
    }

    fn virtual_path(&self, relative: &str) -> io::Result<PathBuf> {
        if relative.is_empty() {
            return Ok(self.root.clone());
        }
        let relative = normalize_relative(relative)?;
        let (first, rest) = relative.split_once('/').unwrap_or((&relative, ""));
        if let Some(name) = self.synced_name().filter(|name| folder_names_match(first, name)) {
            // A local collision keeps the existing local namespace accessible.
            if !self.root.join(name).exists() {
                let synced = self.active_synced_root().ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotFound, "Synced folder is unavailable.")
                })?;
                return Ok(if rest.is_empty() { synced.to_path_buf() } else { synced.join(rest) });
            }
        }
        Ok(self.root.join(relative))
    }

    pub fn relative_path(&self, path: &Path) -> Option<String> {
        if let Ok(relative) = path.strip_prefix(&self.root) {
            return normalize_relative(relative.to_str()?).ok();
        }
        let relative = path.strip_prefix(self.synced_folder.as_deref()?).ok()?;
        let relative = normalize_relative(relative.to_str()?).ok()?;
        Some(join_folder(self.synced_name()?, &relative))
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
        if let Some(root) = self.active_synced_root()
            && let Some(name) = self.synced_name()
        {
            set.insert(name.to_string());
            let mut synced = std::collections::BTreeSet::new();
            collect_dirs(root, root, &mut synced);
            set.extend(synced.into_iter().map(|folder| join_folder(name, &folder)));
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

    pub fn task_notes(&self) -> Vec<usize> {
        let mut indices: Vec<_> = self
            .notes
            .iter()
            .enumerate()
            .filter_map(|(index, note)| (!note.tasks.is_empty()).then_some(index))
            .collect();
        indices.sort_by(|&a, &b| {
            let (a, b) = (&self.notes[a], &self.notes[b]);
            b.modified
                .cmp(&a.modified)
                .then_with(|| a.title.cmp(&b.title))
        });
        indices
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

    /// Fuzzy match on titles across notes and tasks for the quick switcher, best match first.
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
                if index == 0 && self.synced_name().is_some_and(|name| folder_names_match(name, part)) {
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

    pub fn append_tasks(&mut self, path: &Path, lines: &[String]) -> io::Result<usize> {
        let mut lines = lines
            .iter()
            .flat_map(|line| line.lines())
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .peekable();
        if lines.peek().is_none() {
            return Ok(0);
        }
        let i = self.index_of(path).ok_or_else(stale_task)?;
        let revision = Arc::clone(&self.notes[i].revision);
        let newline: &[u8] = if self.notes[i].crlf { b"\r\n" } else { b"\n" };
        let trailing_newline = revision.is_empty() || revision.ends_with(b"\n");
        let mut raw = revision.to_vec();
        let mut marker_offsets = Vec::new();
        let mut count = 0;
        for line in lines {
            if !raw.is_empty() && !raw.ends_with(b"\n") {
                raw.extend_from_slice(newline);
            }
            let prefix_len = String::from_utf8_lossy(&raw).replace("\r\n", "\n").len();
            marker_offsets.push(prefix_len + 2);
            raw.extend_from_slice(b"- [ ] ");
            raw.extend_from_slice(line.as_bytes());
            count += 1;
        }
        if trailing_newline {
            raw.extend_from_slice(newline);
        }
        let candidate = String::from_utf8_lossy(&raw).replace("\r\n", "\n");
        let indexed = tasks::index(&candidate);
        if !marker_offsets.iter().all(|&offset| {
            indexed
                .iter()
                .any(|task| task.marker.start == offset && task.status == TaskStatus::Open)
        }) {
            return Err(invalid_input(
                "Could not append task at the end of this note.",
            ));
        }
        self.write_checked(i, path, &revision, raw)?;
        Ok(count)
    }

    /// Write new content for a note to disk and update the index.
    pub fn save(&mut self, path: &Path, content: &str) -> io::Result<()> {
        let _lock = self.lock_writes()?;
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

    pub fn add_task(
        &mut self,
        path: &Path,
        expected_hash: Option<&str>,
        label: &str,
        status: TaskStatus,
        due: Option<SimpleDate>,
        heading: Option<&str>,
    ) -> io::Result<usize> {
        let i = self.refresh_checked_hash(path, expected_hash)?;
        let note = &self.notes[i];
        let label = label.trim();
        if label.is_empty() || label.contains(['\r', '\n']) {
            return Err(invalid_input("Expected a nonempty single-line task label."));
        }
        let marker = match status {
            TaskStatus::Open => ' ',
            TaskStatus::Done => 'x',
            TaskStatus::Dropped => '-',
        };
        let mut line = format!("- [{marker}] {label}");
        if let Some(date) = due {
            line.push_str(&format!(" due:{}", date.format()));
        }
        let offset = match heading {
            Some(heading) => heading_end(&note.content, heading)?,
            None => note.content.len(),
        };
        let newline = note.newline();
        let revision = Arc::clone(&note.revision);
        let split = original_end_offset(&revision, offset).ok_or_else(stale_task)?;
        let (before, after) = revision.split_at(split);
        let mut raw = before.to_vec();
        let mut marker_offset = offset + 2;
        if !before.is_empty() && !before.ends_with(b"\n") {
            raw.extend_from_slice(newline);
            marker_offset += 1;
        }
        raw.extend_from_slice(line.as_bytes());
        if !after.is_empty() || before.is_empty() || before.ends_with(b"\n") {
            raw.extend_from_slice(newline);
        }
        if !after.is_empty() {
            raw.extend_from_slice(newline);
        }
        raw.extend_from_slice(after);
        let candidate = String::from_utf8_lossy(&raw).replace("\r\n", "\n");
        let index = tasks::index(&candidate).iter()
            .position(|task| task.marker.start == marker_offset && task.status == status)
            .ok_or_else(|| invalid_input("The task could not be parsed at the insertion point."))?;
        self.write_checked(i, path, &revision, raw)?;
        Ok(index)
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

    /// Validate the displayed task against disk before using its source range.
    pub fn resolve_task(
        &mut self,
        path: &Path,
        revision: &[u8],
        marker: Range<usize>,
    ) -> io::Result<(usize, usize)> {
        let i = self.index_of(path).ok_or_else(stale_task)?;
        self.check_revision(i, revision)?;
        let task = self.notes[i]
            .tasks
            .iter()
            .position(|task| task.marker == marker)
            .ok_or_else(stale_task)?;
        Ok((i, task))
    }

    pub fn delete_task(
        &mut self,
        path: &Path,
        revision: &[u8],
        marker: Range<usize>,
    ) -> io::Result<()> {
        let (i, task_idx) = self.resolve_task(path, revision, marker.clone())?;
        let line = self.notes[i].tasks[task_idx].line.clone();
        let start = original_offset(revision, line.start).ok_or_else(stale_task)?;
        let end = original_end_offset(revision, line.end).ok_or_else(stale_task)?;
        let mut raw = revision.to_vec();
        remove_line_range(&mut raw, start, end);
        self.write_checked(i, path, revision, raw)
    }

    pub fn purge_dropped_tasks(&mut self) -> io::Result<usize> {
        let mut count = 0;
        let paths: Vec<_> = self.notes.iter()
            .filter(|note| note.tasks.iter().any(|task| task.is_dropped()))
            .map(|note| note.path.clone())
            .collect();
        for path in paths {
            let Some(i) = self.notes.iter().position(|note| note.path == path) else {
                continue;
            };
            let dropped: Vec<_> = self.notes[i]
                .tasks
                .iter()
                .filter(|t| t.is_dropped())
                .map(|t| t.line.clone())
                .collect();
            if dropped.is_empty() {
                continue;
            }
            let revision = self.notes[i].revision.to_vec();
            let mut raw = revision.clone();
            for line in dropped.iter().rev() {
                let start = original_offset(&revision, line.start).ok_or_else(stale_task)?;
                let end = original_end_offset(&revision, line.end).ok_or_else(stale_task)?;
                remove_line_range(&mut raw, start, end);
            }
            count += dropped.len();
            self.write_checked(i, &path, &revision, raw)?;
        }
        Ok(count)
    }

    pub fn toggle_task(
        &mut self,
        path: &Path,
        revision: &[u8],
        marker: Range<usize>,
        checked: bool,
    ) -> io::Result<()> {
        self.set_task_status(
            path,
            revision,
            marker,
            if checked {
                TaskStatus::Done
            } else {
                TaskStatus::Open
            },
        )
    }

    pub fn set_task_status(
        &mut self,
        path: &Path,
        revision: &[u8],
        marker: Range<usize>,
        status: TaskStatus,
    ) -> io::Result<()> {
        self.update_task(path, revision, marker, Some(status))
    }

    pub fn update_task(
        &mut self,
        path: &Path,
        expected_revision: &[u8],
        marker: Range<usize>,
        status: Option<TaskStatus>,
    ) -> io::Result<()> {
        let revision = expected_revision;
        let (i, task_idx) = self.resolve_task(path, revision, marker.clone())?;
        let note = &self.notes[i];
        let task = &note.tasks[task_idx];
        let mut raw = revision.to_vec();
        if let Some(status) = status.filter(|status| *status != task.status) {
            let open = original_offset(revision, marker.start).ok_or_else(stale_task)?;
            let close = original_offset(revision, marker.end - 1).ok_or_else(stale_task)?;
            if revision[open] != b'[' || revision[close] != b']' {
                return Err(stale_task());
            }
            let mark = match status {
                TaskStatus::Open => b' ',
                TaskStatus::Done => b'x',
                TaskStatus::Dropped => b'-',
            };
            raw.splice(open + 1..close, [mark]);
        }
        if raw == revision {
            return Ok(());
        }
        self.write_checked(i, path, revision, raw)
    }

    pub fn edit_task_label(
        &mut self,
        path: &Path,
        expected_revision: &[u8],
        marker: Range<usize>,
        new_label: &str,
    ) -> io::Result<()> {
        let (i, task_idx) = self.resolve_task(path, expected_revision, marker)?;
        if new_label.trim().is_empty() {
            return Err(invalid_input("Task label cannot be empty."));
        }
        if new_label.contains(['\r', '\n']) {
            return Err(invalid_input("Task label must be a single line."));
        }
        let text = std::str::from_utf8(expected_revision).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "Task note is not valid UTF-8.")
        })?;
        let raw_marker = tasks::index(text)
            .get(task_idx)
            .map(|task| task.marker.clone())
            .ok_or_else(stale_task)?;
        let updated = tasks::set_task_label(text, raw_marker, new_label).ok_or_else(stale_task)?;
        if updated.as_bytes() == expected_revision {
            return Ok(());
        }
        self.write_checked(i, path, expected_revision, updated.into_bytes())
    }

    pub fn task_edit_label(&self, path: &Path, marker: Range<usize>) -> Option<String> {
        let note = self.notes.get(self.index_of(path)?)?;
        tasks::editable_task_label(&note.content, marker)
    }

    /// Swap two task items in the same checklist section, preserving surrounding
    /// text and line endings. Returns the moved task's new marker start offset.
    pub fn swap_tasks(
        &mut self,
        path: &Path,
        revision: &[u8],
        from_marker: Range<usize>,
        to_marker: Range<usize>,
    ) -> io::Result<usize> {
        let (i, from_idx) = self.resolve_task(path, revision, from_marker.clone())?;
        let to_idx = self.notes[i]
            .tasks
            .iter()
            .position(|task| task.marker == to_marker)
            .ok_or_else(stale_task)?;
        if from_idx == to_idx {
            return Ok(from_marker.start);
        }
        let from_task = &self.notes[i].tasks[from_idx];
        let to_task = &self.notes[i].tasks[to_idx];
        if from_task.list_id.is_none()
            || from_task.list_id != to_task.list_id
            || from_task.blockquote_depth != to_task.blockquote_depth
        {
            return Err(stale_task());
        }
        let blockquote_depth = from_task.blockquote_depth;
        let (first, first_marker_end, second, second_marker_end, moving_down) =
            if from_task.item.start < to_task.item.start {
                (
                    from_task.item.clone(),
                    from_task.marker_end,
                    to_task.item.clone(),
                    to_task.marker_end,
                    true,
                )
            } else {
                (
                    to_task.item.clone(),
                    to_task.marker_end,
                    from_task.item.clone(),
                    from_task.marker_end,
                    false,
                )
            };
        if first.start >= first.end || second.start >= second.end || first.end > second.start {
            return Err(stale_task());
        }

        let raw_a_start = original_offset(revision, first.start).ok_or_else(stale_task)?;
        let raw_a_marker_end =
            original_end_offset(revision, first_marker_end).ok_or_else(stale_task)?;
        let raw_a_end = original_end_offset(revision, first.end).ok_or_else(stale_task)?;
        let raw_b_start = original_offset(revision, second.start).ok_or_else(stale_task)?;
        let raw_b_marker_end =
            original_end_offset(revision, second_marker_end).ok_or_else(stale_task)?;
        let raw_b_end = original_end_offset(revision, second.end).ok_or_else(stale_task)?;
        if raw_a_start >= raw_a_marker_end
            || raw_a_marker_end >= raw_a_end
            || raw_b_start >= raw_b_marker_end
            || raw_b_marker_end >= raw_b_end
            || raw_a_end > raw_b_start
            || raw_b_end > revision.len()
        {
            return Err(stale_task());
        }

        let slot_a = split_slot(revision, raw_a_start, raw_a_marker_end, raw_a_end);
        let slot_b = split_slot(revision, raw_b_start, raw_b_marker_end, raw_b_end);
        let new_slot1 = build_swapped_slot(&slot_a, &slot_b, blockquote_depth);
        let new_slot2 = build_swapped_slot(&slot_b, &slot_a, blockquote_depth);

        let new_slot1_norm_len = String::from_utf8_lossy(&new_slot1)
            .replace("\r\n", "\n")
            .len();
        let slot2_start = first.start + new_slot1_norm_len + (second.start - first.end);
        let moved_slot_start = if moving_down { slot2_start } else { first.start };

        let mut raw = Vec::with_capacity(revision.len());
        raw.extend_from_slice(&revision[..raw_a_start]);
        raw.extend_from_slice(&new_slot1);
        raw.extend_from_slice(&revision[raw_a_end..raw_b_start]);
        raw.extend_from_slice(&new_slot2);
        raw.extend_from_slice(&revision[raw_b_end..]);

        let candidate = String::from_utf8_lossy(&raw).replace("\r\n", "\n");
        let parsed = tasks::index(&candidate);
        let slot1_task = parsed.iter().find(|task| task.item.start == first.start);
        let slot2_task = parsed.iter().find(|task| task.item.start == slot2_start);
        let preserved = parsed.len() == self.notes[i].tasks.len()
            && matches!(
                (slot1_task, slot2_task),
                (Some(a), Some(b)) if a.list_id.is_some() && a.list_id == b.list_id
            );
        if !preserved {
            return Err(io::Error::other(
                "Could not reorder these tasks without changing the note's Markdown structure.",
            ));
        }

        self.write_checked(i, path, revision, raw)?;
        let new_marker_start = self
            .index_of(path)
            .and_then(|idx| {
                self.notes[idx]
                    .tasks
                    .iter()
                    .find(|task| task.item.start == moved_slot_start)
                    .map(|task| task.marker.start)
            })
            .unwrap_or(moved_slot_start);
        Ok(new_marker_start)
    }

    fn lock_writes(&self) -> io::Result<fs::File> {
        let path = self.root.join(".notes-write.lock");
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
        let root = self.root.canonicalize()?;
        verify_open_file(&file, &path, &root.join(".notes-write.lock"))?;
        file.lock()?;
        Ok(file)
    }

    fn write_checked(
        &mut self,
        i: usize,
        path: &Path,
        revision: &[u8],
        raw: Vec<u8>,
    ) -> io::Result<()> {
        let _lock = self.lock_writes()?;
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
        let _lock = self.lock_writes()?;
        self.trash_note(path)
    }

    pub fn delete_checked(&mut self, path: &Path, expected_hash: &str) -> io::Result<()> {
        let _lock = self.lock_writes()?;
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
        let _lock = self.lock_writes()?;
        let dir = self.virtual_path(folder)?;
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

fn heading_end(content: &str, title: &str) -> io::Result<usize> {
    let root = to_mdast(content, &ParseOptions::gfm()).map_err(|err| io::Error::other(err.to_string()))?;
    let mut headings = root.children().into_iter().flatten().filter_map(|node| {
        let Node::Heading(heading) = node else { return None };
        Some((node.to_string(), heading.depth, heading.position.as_ref()?.start.offset))
    });
    let (_, depth, _) = headings.by_ref().find(|(name, _, _)| name == title)
        .ok_or_else(|| invalid_input("The Markdown heading was not found."))?;
    Ok(headings.find(|(_, next, _)| *next <= depth)
        .map_or(content.len(), |(_, _, offset)| {
            content[..offset].rfind('\n').map_or(0, |newline| newline + 1)
        }))
}

fn remove_line_range(raw: &mut Vec<u8>, mut start: usize, mut end: usize) {
    if end < raw.len() {
        if raw[end] == b'\r' {
            end += 1;
        }
        if end < raw.len() && raw[end] == b'\n' {
            end += 1;
        }
    } else if start > 0 && raw[start - 1] == b'\n' {
        start -= 1;
        if start > 0 && raw[start - 1] == b'\r' {
            start -= 1;
        }
    }
    raw.drain(start..end);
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

fn line_start_before(bytes: &[u8], offset: usize) -> usize {
    bytes[..offset]
        .iter()
        .rposition(|&b| matches!(b, b'\r' | b'\n'))
        .map_or(0, |pos| pos + 1)
}

fn visual_col_from(mut col: usize, bytes: &[u8]) -> usize {
    for &b in bytes {
        if b == b'\t' {
            col += 4 - (col % 4);
        } else {
            col += 1;
        }
    }
    col
}

struct SlotParts<'a> {
    bq_col: usize,
    marker: &'a [u8],
    post_ws: &'a [u8],
    content: &'a [u8],
    blank_first_line: bool,
}

fn split_slot<'a>(
    revision: &'a [u8],
    raw_start: usize,
    raw_marker_end: usize,
    raw_end: usize,
) -> SlotParts<'a> {
    let line_start = line_start_before(revision, raw_start);
    let bq_col = visual_col_from(0, &revision[line_start..raw_start]);
    let marker = &revision[raw_start..raw_marker_end];
    let after_marker = &revision[raw_marker_end..raw_end];
    let ws_len = after_marker
        .iter()
        .take_while(|&&b| matches!(b, b' ' | b'\t'))
        .count();
    let post_ws = &after_marker[..ws_len];
    let content = &after_marker[ws_len..];
    let blank_first_line = content.first().is_none_or(|b| matches!(b, b'\r' | b'\n'));
    SlotParts {
        bq_col,
        marker,
        post_ws,
        content,
        blank_first_line,
    }
}

// Place `src`'s content into `dst`'s slot while keeping `dst`'s marker and
// CommonMark §5.2 content column intact, adjusting continuation indentation
// for any column difference between the two slots.
fn build_swapped_slot(
    dst: &SlotParts<'_>,
    src: &SlotParts<'_>,
    blockquote_depth: usize,
) -> Vec<u8> {
    let src_marker_end = visual_col_from(src.bq_col, src.marker);
    let old_content_col = if src.blank_first_line {
        src_marker_end + 1
    } else {
        visual_col_from(src_marker_end, src.post_ws)
    };
    let dst_marker_end = visual_col_from(dst.bq_col, dst.marker);
    let (new_post_ws, new_content_col): (&[u8], usize) = if src.blank_first_line {
        (b"", dst_marker_end + 1)
    } else if dst.blank_first_line {
        (b" ", dst_marker_end + 1)
    } else {
        (dst.post_ws, visual_col_from(dst_marker_end, dst.post_ws))
    };

    let old_inner = old_content_col.saturating_sub(src.bq_col) as isize;
    let new_inner = new_content_col.saturating_sub(dst.bq_col) as isize;
    let delta = new_inner - old_inner;

    let mut slot = Vec::with_capacity(dst.marker.len() + new_post_ws.len() + src.content.len());
    slot.extend_from_slice(dst.marker);
    slot.extend_from_slice(new_post_ws);
    slot.extend_from_slice(&adjust_continuation_indent(
        src.content,
        delta,
        blockquote_depth,
    ));
    slot
}

fn first_line_end(bytes: &[u8]) -> Option<usize> {
    let pos = bytes.iter().position(|&b| matches!(b, b'\r' | b'\n'))?;
    if bytes[pos] == b'\r' && bytes.get(pos + 1) == Some(&b'\n') {
        Some(pos + 2)
    } else {
        Some(pos + 1)
    }
}

// Adjust continuation-line indentation when a list item moves to a slot with a
// different CommonMark content column (measuring tabs from physical column 0).
fn adjust_continuation_indent(content: &[u8], delta: isize, blockquote_depth: usize) -> Vec<u8> {
    if delta == 0 {
        return content.to_vec();
    }
    let Some(first_end) = first_line_end(content) else {
        return content.to_vec();
    };
    let mut out = Vec::with_capacity(content.len());
    out.extend_from_slice(&content[..first_end]);
    let mut rest = &content[first_end..];
    while !rest.is_empty() {
        let line_end = first_line_end(rest).unwrap_or(rest.len());
        let line = &rest[..line_end];
        rest = &rest[line_end..];
        let mut bq_end = 0;
        let mut seen = 0;
        for (idx, &b) in line.iter().enumerate() {
            if seen == blockquote_depth {
                break;
            }
            match b {
                b' ' | b'\t' => {}
                b'>' => {
                    seen += 1;
                    bq_end = idx + 1;
                }
                _ => break,
            }
        }
        if seen > 0 && line.get(bq_end) == Some(&b' ') {
            bq_end += 1;
        }
        out.extend_from_slice(&line[..bq_end]);
        let tail = &line[bq_end..];
        if tail
            .iter()
            .all(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        {
            out.extend_from_slice(tail);
            continue;
        }
        let ws_len = tail
            .iter()
            .take_while(|&&b| matches!(b, b' ' | b'\t'))
            .count();
        let ws = &tail[..ws_len];
        if ws.contains(&b'\t') {
            let bq_col = visual_col_from(0, &line[..bq_end]);
            let cols = visual_col_from(bq_col, ws).saturating_sub(bq_col);
            let new_cols = (cols as isize + delta).max(0) as usize;
            out.resize(out.len() + new_cols, b' ');
            out.extend_from_slice(&tail[ws_len..]);
        } else if delta > 0 {
            out.resize(out.len() + delta as usize, b' ');
            out.extend_from_slice(tail);
        } else {
            let drop = ws_len.min((-delta) as usize);
            out.extend_from_slice(&tail[drop..]);
        }
    }
    out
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
    fn adds_tasks_to_sections_and_eof_and_rejects_stale_hashes() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::open(dir.path().to_path_buf())?;
        let initial = "Work\r\n====\r\n\r\n- [ ] First\r\n\r\nOverview\r\n\r\n  Next\r\n  ====\r\n\r\n- [ ] Second";
        let path = store.create_with_content("", "Note", "md", initial)?;
        let hash = hash_revision(initial.as_bytes());
        let due = SimpleDate::parse("2026-12-10");
        let index = store.add_task(&path, Some(&hash), "Added", TaskStatus::Dropped, due, Some("Work"))?;
        assert_eq!(index, 1);
        let note = &store.notes[store.index_of(&path).unwrap()];
        assert_eq!(note.tasks[index].due, due);
        assert_eq!(note.tasks[index].status, TaskStatus::Dropped);
        assert!(is_revision_conflict(&store.add_task(&path, Some(&hash), "Stale", TaskStatus::Open, None, None).unwrap_err()));
        assert_eq!(store.add_task(&path, None, "Last", TaskStatus::Done, None, None)?, 3);
        assert_eq!(
            fs::read(&path)?,
            b"Work\r\n====\r\n\r\n- [ ] First\r\n\r\nOverview\r\n\r\n- [-] Added due:2026-12-10\r\n\r\n  Next\r\n  ====\r\n\r\n- [ ] Second\r\n- [x] Last"
        );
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
    fn includes_all_folders_and_lists_notes_with_tasks() -> io::Result<()> {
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
        let mut with_tasks = store.task_notes();
        with_tasks.sort();
        let mut expected = vec![
            store.index_of(&note).unwrap(),
            store.index_of(&task_list).unwrap(),
        ];
        expected.sort();
        assert_eq!(with_tasks, expected);
        Ok(())
    }

    #[test]
    fn appends_tasks_with_existing_line_endings() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::open(dir.path().to_owned())?;
        let note = store.create("", "Checklist")?;
        let lines = [" first ".into(), " ".into(), "second".into()];
        assert_eq!(store.append_tasks(&note, &lines)?, 2);
        assert_eq!(fs::read(&note)?, b"- [ ] first\n- [ ] second\n");
        for (before, after) in [
            (
                "Header\r\n\r\n- [ ] existing\r\n",
                "Header\r\n\r\n- [ ] existing\r\n- [ ] first\r\n- [ ] second\r\n",
            ),
            (
                "Header\r\n\r\n- [ ] existing",
                "Header\r\n\r\n- [ ] existing\r\n- [ ] first\r\n- [ ] second",
            ),
        ] {
            fs::write(&note, before)?;
            store.reload();
            assert_eq!(store.append_tasks(&note, &lines)?, 2);
            assert_eq!(fs::read(&note)?, after.as_bytes());
            assert_eq!(store.notes[store.index_of(&note).unwrap()].tasks.len(), 3);
        }
        let lone_cr = "- [ ] existing\r";
        fs::write(&note, lone_cr)?;
        store.reload();
        assert_eq!(store.append_tasks(&note, &["next".into()])?, 1);
        assert_eq!(fs::read(&note)?, b"- [ ] existing\r\n- [ ] next");
        assert_eq!(store.notes[store.index_of(&note).unwrap()].tasks.len(), 2);
        let fenced = "- [ ] existing\n\n```rust\nfn main() {}\n";
        fs::write(&note, fenced)?;
        store.reload();
        assert!(store.append_tasks(&note, &["inside fence".into()]).is_err());
        assert_eq!(fs::read_to_string(&note)?, fenced);
        assert_eq!(store.notes[store.index_of(&note).unwrap()].tasks.len(), 1);
        Ok(())
    }

    #[test]
    fn updates_status_without_changing_other_bytes() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("Checklist.md");
        fs::write(&path, "Header\r\n\r\n- [ ] Café due:2027-01-01\r\n")?;
        let mut store = Store::open(dir.path().to_owned())?;
        let target = |store: &Store| {
            let note = &store.notes[store.index_of(&path).unwrap()];
            (Arc::clone(&note.revision), note.tasks[0].marker.clone())
        };
        let (stale, stale_marker) = target(&store);
        for (status, marker_text) in [
            (TaskStatus::Done, "[x]"),
            (TaskStatus::Dropped, "[-]"),
            (TaskStatus::Open, "[ ]"),
        ] {
            let (revision, marker) = target(&store);
            store.set_task_status(&path, &revision, marker, status)?;
            assert_eq!(store.notes[0].tasks[0].status, status);
            assert_eq!(
                fs::read_to_string(&path)?,
                format!("Header\r\n\r\n- {marker_text} Café due:2027-01-01\r\n")
            );
            if status == TaskStatus::Done {
                assert!(
                    store
                        .set_task_status(&path, &stale, stale_marker.clone(), TaskStatus::Done)
                        .is_err()
                );
            }
        }
        Ok(())
    }

    #[test]
    fn edits_task_labels_preserving_checkbox_metadata_indentation_and_crlf() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("Checklist.md");
        fs::write(
            &path,
            "  - [ ] First due:2027-01-01\r\n  - [x] Second due:2027-01-02\r\n  - [-] Third due:2027-01-03\r\n",
        )?;
        let mut store = Store::open(dir.path().to_owned())?;
        let stale = Arc::clone(&store.notes[store.index_of(&path).unwrap()].revision);
        for (index, expected) in [
            "  - [ ] Updated due:2027-01-01\r\n",
            "  - [x] Updated due:2027-01-02\r\n",
            "  - [-] Updated due:2027-01-03\r\n",
        ]
        .into_iter()
        .enumerate()
        {
            let note_index = store.index_of(&path).unwrap();
            let revision = Arc::clone(&store.notes[note_index].revision);
            let marker = store.notes[note_index].tasks[index].marker.clone();
            assert_eq!(
                fs::read(&path)?,
                revision.as_ref(),
                "revision before task {index}"
            );
            assert!(
                store.resolve_task(&path, &revision, marker.clone()).is_ok(),
                "resolve task {index}"
            );
            store
                .edit_task_label(&path, &revision, marker, " Updated ")
                .unwrap_or_else(|err| panic!("editing task {index}: {err}"));
            assert!(String::from_utf8_lossy(&fs::read(&path)?).contains(expected));
        }
        let note_index = store.index_of(&path).unwrap();
        let marker = store.notes[note_index].tasks[0].marker.clone();
        assert!(
            store
                .edit_task_label(&path, &stale, marker.clone(), "Stale")
                .is_err()
        );
        let revision = Arc::clone(&store.notes[note_index].revision);
        assert!(
            store
                .edit_task_label(&path, &revision, marker, " \t ")
                .is_err()
        );
        assert_eq!(
            fs::read(&path)?,
            b"  - [ ] Updated due:2027-01-01\r\n  - [x] Updated due:2027-01-02\r\n  - [-] Updated due:2027-01-03\r\n"
        );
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
    fn delete_task_removes_single_line_and_rejects_stale_revision() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("Tasks.md");
        fs::write(&path, "- [-] First\r\n- [ ] Keep\r\n- [-] Middle\r\n- [-] Last")?;

        let mut store = Store::open(dir.path().to_path_buf())?;
        let rev0 = store.notes[0].revision.to_vec();
        let middle_marker = store.notes[0].tasks[2].marker.clone();
        store.delete_task(&path, &rev0, middle_marker.clone())?;
        assert_eq!(
            fs::read_to_string(&path)?,
            "- [-] First\r\n- [ ] Keep\r\n- [-] Last"
        );

        // Stale revision must fail.
        assert!(store.delete_task(&path, &rev0, middle_marker).is_err());

        // Delete first line.
        let rev1 = store.notes[0].revision.to_vec();
        let first_marker = store.notes[0].tasks[0].marker.clone();
        store.delete_task(&path, &rev1, first_marker)?;
        assert_eq!(fs::read_to_string(&path)?, "- [ ] Keep\r\n- [-] Last");

        // Delete last line without trailing newline.
        let rev2 = store.notes[0].revision.to_vec();
        let last_marker = store.notes[0].tasks[1].marker.clone();
        store.delete_task(&path, &rev2, last_marker)?;
        assert_eq!(fs::read_to_string(&path)?, "- [ ] Keep");
        Ok(())
    }

    #[test]
    fn purge_dropped_tasks_removes_only_dropped_lines_across_notes() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let a = dir.path().join("A.md");
        let b = dir.path().join("B.md");
        fs::write(&a, "- [ ] Open A\n- [-] Drop A1\n- [x] Done A\n- [-] Drop A2")?;
        fs::write(&b, "- [-] Drop B1\r\n- [ ] Open B\r\n")?;

        let mut store = Store::open(dir.path().to_path_buf())?;
        let removed = store.purge_dropped_tasks()?;
        assert_eq!(removed, 3);
        assert_eq!(fs::read_to_string(&a)?, "- [ ] Open A\n- [x] Done A");
        assert_eq!(fs::read_to_string(&b)?, "- [ ] Open B\r\n");
        assert_eq!(store.purge_dropped_tasks()?, 0);
        Ok(())
    }
}
