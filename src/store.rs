//! Note storage: plain `.md` / `.txt` files under one root folder.
//! Everything is kept in memory so search and tag filtering are instant.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use crate::tasks::{self, NoteTask};

pub struct Note {
    pub path: PathBuf,
    /// Folder relative to the root, with `/` separators. Empty for the root.
    pub folder: String,
    pub title: String,
    pub content: String,
    lower: String,
    pub tags: Vec<String>,
    pub modified: SystemTime,
    pub tasks: Vec<NoteTask>,
    pub revision: Arc<[u8]>,
    /// The file uses Windows line endings; they are kept when saving.
    crlf: bool,
}

impl Note {
    fn load(root: &Path, path: PathBuf) -> Option<Note> {
        let raw = fs::read(&path).ok()?;
        let modified = fs::metadata(&path)
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let folder = path
            .parent()
            .and_then(|p| p.strip_prefix(root).ok())
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        let title = path.file_stem()?.to_string_lossy().into_owned();
        let mut note = Note {
            path,
            folder,
            title,
            content: String::new(),
            lower: String::new(),
            tags: Vec::new(),
            modified,
            tasks: Vec::new(),
            revision: Arc::from([]),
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
}

impl Store {
    pub fn open(root: PathBuf) -> io::Result<Store> {
        fs::create_dir_all(&root)?;
        let mut store = Store {
            root,
            notes: Vec::new(),
        };
        store.reload();
        Ok(store)
    }

    /// Re-read every note from disk.
    pub fn reload(&mut self) {
        let mut paths = Vec::new();
        collect_files(&self.root, &mut paths);
        self.notes = paths
            .into_iter()
            .filter_map(|p| Note::load(&self.root, p))
            .collect();
        self.sort();
    }

    fn sort(&mut self) {
        self.notes.sort_by(|a, b| b.modified.cmp(&a.modified));
    }

    pub fn index_of(&self, path: &Path) -> Option<usize> {
        self.notes.iter().position(|n| n.path == path)
    }

    /// All folders that contain notes (plus their parents), sorted.
    pub fn folders(&self) -> Vec<String> {
        let mut set = std::collections::BTreeSet::new();
        collect_dirs(&self.root, &self.root, &mut set);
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
            if let Some(tag) = tag {
                if !note.tags.iter().any(|t| t == tag) {
                    continue;
                }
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

    /// Fuzzy match on titles for the quick switcher, best match first.
    pub fn fuzzy_titles(&self, query: &str) -> Vec<usize> {
        let query = query.trim().to_lowercase();
        let mut scored: Vec<(i32, usize)> = self
            .notes
            .iter()
            .enumerate()
            .filter_map(|(i, n)| fuzzy_score(&query, &n.title.to_lowercase()).map(|s| (s, i)))
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0));
        scored.into_iter().map(|(_, i)| i).collect()
    }

    /// Create an empty note. `folder` is relative to the root. Returns its path.
    pub fn create(&mut self, folder: &str, title: &str) -> io::Result<PathBuf> {
        let name = sanitize(title);
        let name = if name.is_empty() { "Untitled".to_string() } else { name };
        let dir = self.root.join(folder);
        fs::create_dir_all(&dir)?;
        let mut path = dir.join(format!("{name}.md"));
        let mut n = 2;
        while path.exists() {
            path = dir.join(format!("{name} {n}.md"));
            n += 1;
        }
        fs::write(&path, "")?;
        if let Some(note) = Note::load(&self.root, path.clone()) {
            self.notes.insert(0, note);
        }
        Ok(path)
    }

    pub fn create_folder(&mut self, folder: &str) -> io::Result<()> {
        let clean: Vec<String> = folder
            .split(['/', '\\'])
            .map(sanitize)
            .filter(|p| !p.is_empty())
            .collect();
        if clean.is_empty() {
            return Ok(());
        }
        fs::create_dir_all(self.root.join(clean.join("/")))
    }

    /// Write new content for a note to disk and update the index.
    pub fn save(&mut self, path: &Path, content: &str) -> io::Result<()> {
        let i = self.index_of(path);
        let raw = if i.is_some_and(|i| self.notes[i].crlf) {
            content.replace('\n', "\r\n").into_bytes()
        } else {
            content.as_bytes().to_vec()
        };
        fs::write(path, &raw)?;
        if let Some(i) = i {
            self.update_content(i, raw);
        }
        Ok(())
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

    pub fn toggle_task(
        &mut self,
        path: &Path,
        revision: &[u8],
        marker: Range<usize>,
        checked: bool,
    ) -> io::Result<()> {
        let (i, task) = self.resolve_task(path, revision, marker.clone())?;
        if self.notes[i].tasks[task].checked == checked {
            return Ok(());
        }
        let open = original_offset(revision, marker.start).ok_or_else(stale_task)?;
        let close = original_offset(revision, marker.end - 1).ok_or_else(stale_task)?;
        if revision[open] != b'[' || revision[close] != b']' {
            return Err(stale_task());
        }
        let mut raw = revision.to_vec();
        // A line break inside an open marker is also valid Markdown.
        raw.splice(open + 1..close, [if checked { b'x' } else { b' ' }]);
        self.write_checked(i, path, revision, raw)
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

    fn write_checked(
        &mut self,
        i: usize,
        path: &Path,
        revision: &[u8],
        raw: Vec<u8>,
    ) -> io::Result<()> {
        let destination = fs::canonicalize(path)?;
        let pending = stage_write(&destination, &raw)?;
        self.check_revision(i, revision)?;
        if fs::canonicalize(path)? != destination {
            return Err(stale_task());
        }
        replace_staged_file(pending, &destination)?;
        self.update_content(i, raw);
        Ok(())
    }

    fn check_revision(&mut self, index: usize, revision: &[u8]) -> io::Result<()> {
        let path = &self.notes[index].path;
        match fs::read(path) {
            Ok(raw) => {
                let matches = raw == revision && self.notes[index].revision.as_ref() == revision;
                if raw != self.notes[index].revision.as_ref() {
                    self.update_content(index, raw);
                }
                if matches { Ok(()) } else { Err(stale_task()) }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                self.notes.remove(index);
                Err(stale_task())
            }
            Err(err) => Err(err),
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
        fs::rename(path, &new_path)?;
        if let Some(i) = self.index_of(path) {
            self.notes[i].path = new_path.clone();
            self.notes[i].title = name;
        }
        Ok(new_path)
    }

    /// Move a note into the hidden `.trash` folder under the root, so a
    /// delete can be undone by moving the file back.
    pub fn delete(&mut self, path: &Path) -> io::Result<()> {
        let trash = self.root.join(".trash");
        fs::create_dir_all(&trash)?;
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let mut target = trash.join(&name);
        let mut n = 2;
        while target.exists() {
            target = trash.join(format!("{n} {name}"));
            n += 1;
        }
        fs::rename(path, target)?;
        self.notes.retain(|n| n.path != path);
        Ok(())
    }

    /// Move a note into `folder` (relative to the root, empty for the root).
    /// A name clash gets a number appended; nothing is overwritten.
    pub fn move_note(&mut self, path: &Path, folder: &str) -> io::Result<PathBuf> {
        let dir = self.root.join(folder);
        if path.parent() == Some(dir.as_path()) {
            return Ok(path.to_path_buf());
        }
        fs::create_dir_all(&dir)?;
        let (stem, ext) = stem_and_ext(path);
        let target = unique_file(&dir, &stem, &ext);
        fs::rename(path, &target)?;
        // Reloading the one note refreshes its path, folder and title.
        if let (Some(i), Some(note)) = (self.index_of(path), Note::load(&self.root, target.clone())) {
            self.notes[i] = note;
        }
        Ok(target)
    }

    /// Copy a note into `folder`. When the name is taken, which is always the
    /// case inside the same folder, the copy is called "<name> copy".
    pub fn copy_note(&mut self, path: &Path, folder: &str) -> io::Result<PathBuf> {
        let dir = self.root.join(folder);
        fs::create_dir_all(&dir)?;
        let (stem, ext) = stem_and_ext(path);
        let mut target = dir.join(format!("{stem}.{ext}"));
        if target.exists() {
            target = unique_file(&dir, &format!("{stem} copy"), &ext);
        }
        fs::copy(path, &target)?;
        self.add_loaded(target.clone());
        Ok(target)
    }

    /// Copy external `.md` / `.txt` files into `folder`; originals are left
    /// alone. Files already inside the root are returned as they are. Gives
    /// the note paths and the number of unsupported files that were skipped.
    pub fn import(&mut self, files: &[PathBuf], folder: &str) -> io::Result<(Vec<PathBuf>, usize)> {
        let dir = self.root.join(folder);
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
                fs::copy(file, &target)?;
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
        if !new_folder.eq_ignore_ascii_case(folder) && self.root.join(&new_folder).exists() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "a folder with that name already exists",
            ));
        }
        fs::rename(self.root.join(folder), self.root.join(&new_folder))?;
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
        if self.root.join(&new_folder).exists() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "a folder with that name already exists there",
            ));
        }
        fs::rename(self.root.join(folder), self.root.join(&new_folder))?;
        self.reload();
        Ok(new_folder)
    }

    /// Move a whole folder into the root's `.trash`, like `delete` does for notes.
    pub fn delete_folder(&mut self, folder: &str) -> io::Result<()> {
        let trash = self.root.join(".trash");
        fs::create_dir_all(&trash)?;
        let name = folder.rsplit('/').next().unwrap_or(folder);
        let mut target = trash.join(name);
        let mut n = 2;
        while target.exists() {
            target = trash.join(format!("{n} {name}"));
            n += 1;
        }
        fs::rename(self.root.join(folder), target)?;
        self.reload();
        Ok(())
    }

    /// Load a freshly written file into the index.
    fn add_loaded(&mut self, path: PathBuf) {
        if let Some(note) = Note::load(&self.root, path) {
            self.notes.push(note);
            self.sort();
        }
    }
}

fn stale_task() -> io::Error {
    io::Error::other("The note changed. Review the refreshed tasks and try again.")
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
fn replace_staged_file(pending: tempfile::TempPath, destination: &Path) -> io::Result<()> {
    pending.persist(destination).map_err(Into::into)
}

#[cfg(windows)]
fn replace_staged_file(mut pending: tempfile::TempPath, destination: &Path) -> io::Result<()> {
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
    // SAFETY: Both paths are NUL-terminated and live through the call.
    if unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), MOVEFILE_REPLACE_EXISTING) } == 0 {
        return Err(io::Error::last_os_error());
    }
    pending.disable_cleanup(true);
    Ok(())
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

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if is_hidden(&path) {
            continue;
        }
        if path.is_dir() {
            collect_files(&path, out);
        } else if is_note_file(&path) {
            out.push(path);
        }
    }
}

fn collect_dirs(root: &Path, dir: &Path, out: &mut std::collections::BTreeSet<String>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() && !is_hidden(&path) {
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

/// `#tag` words: `#` at the start of a word, followed by letters, digits,
/// `_`, `-` or `/`, containing at least one letter. Returned lowercase.
fn extract_tags(content: &str) -> Vec<String> {
    let mut tags = Vec::new();
    let mut prev_is_space = true;
    let mut chars = content.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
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
