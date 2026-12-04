use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, BufRead, Write},
    ops::Range,
    path::Path,
    sync::Arc,
    time::UNIX_EPOCH,
};

use serde_json::{Value, json};

use crate::{
    store::{Note, Store, is_private_folder, is_revision_conflict},
    tasks::{NoteTask, SimpleDate, TaskStatus},
};

const PROTOCOL: &str = "2025-03-26";
const MAX_WRITE: usize = 10 * 1024 * 1024;
const RESOURCES: [(&str, &str); 3] = [
    ("notes://index", "Vault index"),
    ("notes://tasks/open", "Open tasks"),
    ("notes://tasks/completed", "Completed tasks"),
];

struct Tool {
    name: &'static str,
    description: &'static str,
    read_only: bool,
    destructive: bool,
    idempotent: bool,
    schema: Value,
}

fn tools() -> Vec<Tool> {
    let string = json!({"type":"string"});
    let boolean = json!({"type":"boolean","default":false});
    let offset = json!({"type":"integer","minimum":0});
    let date = json!({"type":"string","format":"date"});
    let status = json!({"type":"string","enum":["open","done","dropped"]});
    macro_rules! tool {
        ($name:literal, $description:literal, $read:expr, $destructive:expr, $idempotent:expr,
         [$($required:literal),*], {$($properties:tt)*}) => {
            Tool {
                name: $name, description: $description, read_only: $read,
                destructive: $destructive, idempotent: $idempotent,
                schema: json!({"type":"object","properties":{$($properties)*},
                    "required":[$($required),*]}),
            }
        };
    }

    vec![
        tool!("list_notes", "List notes, newest first.", true, false, true, [],
            {"folder":string,"tag":string,"include_tasks":boolean,
             "limit":{"type":"integer","minimum":0,"default":100},
             "offset":{"type":"integer","minimum":0,"default":0}}),
        tool!("search_notes", "Search note titles and content.", true, false, true, ["query"],
            {"query":string,"folder":string,"tag":string,"fuzzy_titles":boolean,
             "include_tasks":boolean,"limit":{"type":"integer","minimum":0,"default":50}}),
        tool!("read_note", "Read a note and its revision.", true, false, true, ["path"],
            {"path":string}),
        tool!("create_note", "Create a note with optional initial content.", false, false, false, ["title"],
            {"title":string,"folder":string,"content":string,
             "ext":{"type":"string","enum":["md","txt"],"default":"md"}}),
        tool!("update_note", "Replace a note if its revision matches.", false, true, false,
            ["path","content","expected_revision"],
            {"path":string,"content":string,"expected_revision":string}),
        tool!("patch_note", "Replace one occurrence or append text if the revision matches.", false, true, false,
            ["path","expected_revision"],
            {"path":string,"expected_revision":string,"old_text":string,"new_text":string,"append":string}),
        tool!("delete_note", "Move a note to the trash.", false, true, true, ["path"],
            {"path":string,"expected_revision":string}),
        tool!("list_tasks", "List tasks by status or note.", true, false, true, [],
            {"status":{"type":"string","enum":["open","deferred","done","dropped","all"],"default":"open"},
             "note_path":string,"folder":string,"tag":string}),
        tool!("add_task", "Add a task to a note or the Tasks inbox.", false, false, false, ["label"],
            {"label":string,"note_path":string,
             "status":{"type":"string","enum":["open","done","dropped"],"default":"open"},
             "defer":date,"due":date,"heading":string,"expected_revision":string}),
        tool!("update_task", "Change a task's status or defer date.", false, true, false,
            ["note_path","revision","marker_start","marker_end"],
            {"note_path":string,"revision":string,"marker_start":offset,"marker_end":offset,
             "status":status,"checked":{"type":"boolean"},
             "defer":{"type":["string","null"],"format":"date"}}),
        tool!("reorder_task", "Swap tasks within a checklist.", false, true, false,
            ["note_path","revision","marker_start","marker_end"],
            {"note_path":string,"revision":string,"marker_start":offset,"marker_end":offset,
             "direction":{"type":"string","enum":["up","down"]},
             "target_marker_start":offset,"target_marker_end":offset}),
    ]
}

type ToolResult = Result<Value, Value>;

pub struct Server {
    store: Store,
    read_only: bool,
    tools: Vec<Tool>,
}

impl Server {
    pub fn new(store: Store, read_only: bool) -> Self {
        Self {
            store,
            read_only,
            tools: tools(),
        }
    }

    pub fn serve(&mut self, input: impl BufRead, mut output: impl Write) -> io::Result<()> {
        for line in input.split(b'\n') {
            let response = match serde_json::from_slice::<Value>(&line?) {
                Ok(Value::Array(batch)) if !batch.is_empty() => {
                    let responses: Vec<_> = batch
                        .iter()
                        .filter_map(|request| self.request(request))
                        .collect();
                    (!responses.is_empty()).then(|| json!(responses))
                }
                Ok(request) => self.request(&request),
                Err(_) => Some(rpc_error(&Value::Null, -32700, "Parse error")),
            };
            if let Some(response) = response {
                serde_json::to_writer(&mut output, &response)?;
                output.write_all(b"\n")?;
                output.flush()?;
            }
        }
        Ok(())
    }

    fn request(&mut self, request: &Value) -> Option<Value> {
        let id = request.get("id");
        let method = request["method"].as_str();
        if request["jsonrpc"] != "2.0"
            || method.is_none()
            || id.is_some_and(|id| !id.is_number() && !id.is_string() && !id.is_null())
        {
            return Some(rpc_error(
                id.unwrap_or(&Value::Null),
                -32600,
                "Invalid request",
            ));
        }
        let id = id?;
        let params = &request["params"];
        let result = match method.unwrap() {
            "initialize" => {
                let version = match params["protocolVersion"].as_str() {
                    Some(version @ (PROTOCOL | "2024-11-05")) => version,
                    _ => PROTOCOL,
                };
                json!({"protocolVersion":version,"capabilities":{"tools":{},"resources":{}},
                    "serverInfo":{"name":"notes-mcp","version":env!("CARGO_PKG_VERSION")}})
            }
            "ping" => json!({}),
            "tools/list" => {
                let entries: Vec<_> = self
                    .tools
                    .iter()
                    .filter(|tool| !self.read_only || tool.read_only)
                    .map(|tool| {
                        json!({"name":tool.name,"description":tool.description,
                        "inputSchema":tool.schema,"annotations":{"readOnlyHint":tool.read_only,
                        "destructiveHint":tool.destructive,"idempotentHint":tool.idempotent}})
                    })
                    .collect();
                json!({"tools":entries})
            }
            "tools/call" => {
                self.store.sync_from_disk();
                let Some(tool) = self.tools.iter().find(|tool| params["name"] == tool.name) else {
                    return Some(rpc_error(id, -32602, "Unknown tool"));
                };
                let empty = json!({});
                let args = params.get("arguments").unwrap_or(&empty);
                if !args.is_object() {
                    return Some(rpc_error(id, -32602, "Expected a tool arguments object"));
                }
                let outcome = if self.read_only && !tool.read_only {
                    Err(error("Server is in read-only mode"))
                } else {
                    self.call(tool.name, args)
                };
                let (body, failed) = match outcome {
                    Ok(body) => (body, false),
                    Err(body) => (body, true),
                };
                json!({"isError":failed,"content":[{"type":"text","text":body.to_string()}]})
            }
            "resources/list" => {
                self.store.sync_from_disk();
                let resources: Vec<_> = RESOURCES
                    .iter()
                    .map(|(uri, name)| json!({"uri":uri,"name":name,"mimeType":"application/json"}))
                    .collect();
                json!({"resources":resources})
            }
            "resources/templates/list" => json!({"resourceTemplates":[
                {"uriTemplate":"notes://note/{path}","name":"Note content"}
            ]}),
            "resources/read" => {
                self.store.sync_from_disk();
                let Some(uri) = params["uri"].as_str() else {
                    return Some(rpc_error(id, -32602, "Expected a resource URI"));
                };
                match self.read_resource(uri) {
                    Some(result) => result,
                    None => return Some(rpc_error(id, -32002, "Resource not found")),
                }
            }
            _ => return Some(rpc_error(id, -32601, "Method not found")),
        };
        Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
    }

    fn read_resource(&self, uri: &str) -> Option<Value> {
        let (mime, text) = match uri {
            "notes://index" => ("application/json", self.index().to_string()),
            "notes://tasks/open" => (
                "application/json",
                self.list_tasks(&json!({"status":"open"})).ok()?.to_string(),
            ),
            "notes://tasks/completed" => (
                "application/json",
                self.list_tasks(&json!({"status":"done"})).ok()?.to_string(),
            ),
            _ => {
                let path = decode_path(uri.strip_prefix("notes://note/")?)?;
                let note = self.find_note(&path).ok()?;
                let mime = if extension(note).eq_ignore_ascii_case("md") {
                    "text/markdown"
                } else {
                    "text/plain"
                };
                (mime, String::from_utf8_lossy(&note.revision).into_owned())
            }
        };
        Some(json!({"contents":[{"uri":uri,"mimeType":mime,"text":text}]}))
    }

    fn visible_notes(&self) -> impl Iterator<Item = &Note> {
        self.store.notes.iter().filter(|note| !note.is_private())
    }

    fn path(&self, note: &Note) -> String {
        self.store.relative_path(&note.path).unwrap_or_else(|| {
            note.path
                .strip_prefix(&self.store.root)
                .expect("Store note paths are inside the vault")
                .to_string_lossy()
                .replace('\\', "/")
        })
    }

    fn find_note(&self, path: &str) -> Result<&Note, Value> {
        if path
            .split_once(['/', '\\'])
            .is_some_and(|(first, _)| is_private_folder(first))
        {
            return Err(error("Note not found"));
        }
        let disk = self
            .store
            .resolve_existing_note_rel(path)
            .map_err(|_| error("Note not found"))?;
        if let Some(i) = self.store.index_of(&disk) {
            return self.public_note(i);
        }
        // Windows also accepts different casing and short names for the same file.
        let canonical = disk.canonicalize().map_err(|_| error("Note not found"))?;
        let root = self
            .store
            .root
            .canonicalize()
            .map_err(|_| error("Note not found"))?;
        let relative = canonical
            .strip_prefix(&root)
            .map_err(|_| error("Note not found"))?;
        let i = self
            .store
            .index_of(&self.store.root.join(relative))
            .ok_or_else(|| error("Note not found"))?;
        self.public_note(i)
    }

    fn public_note(&self, i: usize) -> Result<&Note, Value> {
        let note = &self.store.notes[i];
        if note.is_private() {
            Err(error("Note not found"))
        } else {
            Ok(note)
        }
    }

    fn index(&self) -> Value {
        let mut folders = BTreeSet::new();
        let mut tags = BTreeMap::new();
        let today = SimpleDate::today();
        let mut counts = [0; 4];
        let mut note_count = 0;
        for note in self.visible_notes() {
            note_count += 1;
            let mut folder = note.folder.as_str();
            while !folder.is_empty() {
                folders.insert(folder);
                folder = folder.rsplit_once('/').map_or("", |(parent, _)| parent);
            }
            for tag in &note.tags {
                *tags.entry(tag).or_insert(0) += 1;
            }
            for task in &note.tasks {
                counts[match task.status {
                    TaskStatus::Open if task.is_deferred(today) => 1,
                    TaskStatus::Open => 0,
                    TaskStatus::Done => 2,
                    TaskStatus::Dropped => 3,
                }] += 1;
            }
        }
        json!({"note_count":note_count,"folders":folders,"tags":tags,"open_tasks":counts[0],
            "deferred_tasks":counts[1],"done_tasks":counts[2],"dropped_tasks":counts[3]})
    }

    fn call(&mut self, name: &str, args: &Value) -> ToolResult {
        match name {
            "list_notes" => self.list_notes(args),
            "search_notes" => self.search_notes(args),
            "read_note" => self.read_note(args),
            "create_note" => self.create_note(args),
            "update_note" | "patch_note" | "delete_note" => self.edit_note(name, args),
            "list_tasks" => self.list_tasks(args),
            "add_task" => self.add_task(args),
            "update_task" | "reorder_task" => self.edit_task(name, args),
            _ => unreachable!("only registered tools are dispatched"),
        }
    }

    fn list_notes(&self, args: &Value) -> ToolResult {
        let filter = NoteFilter::new(args)?;
        let limit = integer(args, "limit")?.unwrap_or(100);
        let offset = integer(args, "offset")?.unwrap_or(0);
        let notes: Vec<_> = self
            .visible_notes()
            .filter(|note| filter.matches(note))
            .collect();
        let total = notes.len();
        let today = SimpleDate::today();
        let page: Vec<_> = notes
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|note| {
                json!({"path":self.path(note),"title":note.title,"folder":note.folder,
                "ext":extension(note),"tags":note.tags,"modified_unix":modified(note),
                "open_tasks":note.tasks.iter().filter(|task| task.is_active_open(today)).count(),
                "completed_tasks":note.tasks.iter().filter(|task| task.is_done()).count(),
                "revision":note.revision_hash})
            })
            .collect();
        Ok(json!({"notes":page,"total":total}))
    }

    fn search_notes(&self, args: &Value) -> ToolResult {
        let filter = NoteFilter::new(args)?;
        let query = required(args, "query")?;
        let limit = integer(args, "limit")?.unwrap_or(50);
        let fuzzy = flag(args, "fuzzy_titles")?.unwrap_or(false);
        let mut hits = Vec::new();
        let mut seen = BTreeSet::new();
        let exact = self.store.search_all(query);
        let fuzzy_hits = fuzzy
            .then(|| self.store.fuzzy_titles_all(query))
            .unwrap_or_default();
        for (i, snippet) in exact
            .into_iter()
            .map(|hit| (hit.index, hit.snippet))
            .chain(fuzzy_hits.into_iter().map(|i| (i, String::new())))
        {
            if hits.len() == limit {
                break;
            }
            let Ok(note) = self.public_note(i) else {
                continue;
            };
            if filter.matches(note) && seen.insert(i) {
                hits.push(
                    json!({"path":self.path(note),"title":note.title,"folder":note.folder,
                    "tags":note.tags,"snippet":snippet,"modified_unix":modified(note),
                    "revision":note.revision_hash}),
                );
            }
        }
        Ok(json!({"hits":hits}))
    }

    fn read_note(&self, args: &Value) -> ToolResult {
        let note = self.find_note(required(args, "path")?)?;
        let today = SimpleDate::today();
        let tasks: Vec<_> = note
            .tasks
            .iter()
            .map(|task| self.task_json(note, task, today))
            .collect();
        Ok(
            json!({"path":self.path(note),"title":note.title,"folder":note.folder,
            "content":note.content,"tags":note.tags,"tasks":tasks,
            "modified_unix":modified(note),"revision":note.revision_hash}),
        )
    }

    fn create_note(&mut self, args: &Value) -> ToolResult {
        let folder = string(args, "folder")?.unwrap_or("").replace('\\', "/");
        if is_private_folder(&folder) {
            return Err(error("Folder not allowed"));
        }
        let title = required(args, "title")?;
        let ext = string(args, "ext")?.unwrap_or("md");
        if !matches!(ext, "md" | "txt") {
            return Err(error("Expected md or txt for ext"));
        }
        let content = string(args, "content")?.unwrap_or("");
        check_size(content.len())?;
        let target = self
            .store
            .resolve_new_note_rel(&folder, title, ext)
            .map_err(io_error)?;
        if let Some(i) = self.store.notes.iter().position(|note| {
            note.path == target
                || (cfg!(windows)
                    && note
                        .path
                        .as_os_str()
                        .eq_ignore_ascii_case(target.as_os_str()))
        }) {
            self.public_note(i)?;
        }
        let path = self
            .store
            .create_with_content(&folder, title, ext, content)
            .map_err(io_error)?;
        let note = self.stored_note(&path)?;
        // These fields are derived from the creation request, even if it adds a private tag.
        Ok(
            json!({"path":self.path(note),"title":note.title,"folder":note.folder,"revision":note.revision_hash}),
        )
    }

    fn edit_note(&mut self, name: &str, args: &Value) -> ToolResult {
        let note = self.find_note(required(args, "path")?)?;
        let path = note.path.clone();
        let relative = self.path(note);
        let expected = if name == "delete_note" {
            string(args, "expected_revision")?
        } else {
            Some(required(args, "expected_revision")?)
        };
        check_revision(note, &relative, expected)?;
        let result = match name {
            "update_note" => {
                let content = required(args, "content")?;
                check_size(encoded_len(content, uses_crlf(note)))?;
                self.store
                    .save_checked_hash(&path, expected.unwrap(), content)
            }
            "patch_note" => {
                let append = string(args, "append")?;
                let old = string(args, "old_text")?;
                let new = string(args, "new_text")?;
                let expected = expected.unwrap();
                let crlf = uses_crlf(note);
                match (old, new, append) {
                    (None, None, Some(append)) => {
                        let separator = if !append.is_empty()
                            && !note.revision.is_empty()
                            && !note.revision.ends_with(b"\n")
                            && !(append.starts_with('\n') || (crlf && append.starts_with("\r\n")))
                        {
                            if crlf { 2 } else { 1 }
                        } else {
                            0
                        };
                        check_size(note.revision.len() + encoded_len(append, crlf) + separator)?;
                        self.store.append_note(&path, expected, append)
                    }
                    (Some(old), Some(new), None) => {
                        let old = old.replace("\r\n", "\n");
                        // The raw UTF-8 can contain replacement characters introduced by decoding.
                        // Subtract only bytes guaranteed to be removed.
                        let removed = if note.content.contains(&old) {
                            old.chars()
                                .map(|ch| if ch == '\u{fffd}' { 1 } else { ch.len_utf8() })
                                .sum()
                        } else {
                            0
                        };
                        check_size(
                            note.revision.len().saturating_sub(removed) + encoded_len(new, crlf),
                        )?;
                        self.store.patch_note(&path, expected, &old, new)
                    }
                    _ => return Err(error("Provide append or both old_text and new_text")),
                }
            }
            "delete_note" => {
                let trash = self.store.root.join(".trash");
                match fs::symlink_metadata(&trash) {
                    Ok(meta) if is_link(&meta) => return Err(error("Trash folder not allowed")),
                    Ok(_) => {}
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => return Err(io_error(err)),
                }
                let raw = fs::read(&path).map_err(|_| error("Note not found"))?;
                if raw.as_slice() != note.revision.as_ref() {
                    return Err(self.conflict(&relative));
                }
                self.store.delete(&path)
            }
            _ => unreachable!(),
        };
        self.check_write(result, &relative)?;
        if name == "delete_note" {
            return Ok(json!({"deleted_path":relative,"trashed":true}));
        }
        let note = self.stored_note(&path)?;
        Ok(json!({"path":relative,"revision":note.revision_hash,
            "tags":note.tags.iter().filter(|tag| tag.as_str() != "private").collect::<Vec<_>>(),
            "open_tasks":note.tasks.iter().filter(|task| task.is_active_open(SimpleDate::today())).count()}))
    }

    fn stored_note(&self, path: &Path) -> Result<&Note, Value> {
        self.store
            .index_of(path)
            .map(|i| &self.store.notes[i])
            .ok_or_else(|| error("Note not found"))
    }

    fn check_write<T>(&mut self, result: io::Result<T>, path: &str) -> Result<T, Value> {
        result.map_err(|err| {
            if is_revision_conflict(&err) {
                self.conflict(path)
            } else {
                io_error(err)
            }
        })
    }

    fn conflict(&mut self, path: &str) -> Value {
        self.store.sync_from_disk();
        match self.stored_note(&self.store.root.join(path)) {
            Ok(note) if note.is_private() => error("Note not found"),
            Ok(note) => revision_error(path, Some(&note.revision_hash)),
            Err(_) => revision_error(path, None),
        }
    }

    fn list_tasks(&self, args: &Value) -> ToolResult {
        let status = string(args, "status")?.unwrap_or("open");
        if !matches!(status, "all" | "open" | "deferred" | "done" | "dropped") {
            return Err(error("Unknown task status"));
        }
        let folder = string(args, "folder")?;
        let tag = string(args, "tag")?;
        let path = string(args, "note_path")?
            .map(|path| self.find_note(path))
            .transpose()?;
        let today = SimpleDate::today();
        let mut tasks = Vec::new();
        for note in self.visible_notes() {
            if path.is_some_and(|selected| selected.path != note.path)
                || !matches_filter(note, folder, tag)
            {
                continue;
            }
            for task in &note.tasks {
                let matched = match status {
                    "open" => task.is_active_open(today),
                    "deferred" => task.is_deferred(today),
                    "done" => task.is_done(),
                    "dropped" => task.is_dropped(),
                    _ => true,
                };
                if matched {
                    tasks.push(self.task_json(note, task, today));
                }
            }
        }
        Ok(json!({"tasks":tasks}))
    }

    fn task_json(&self, note: &Note, task: &NoteTask, today: SimpleDate) -> Value {
        let status = match task.status {
            TaskStatus::Open => "open",
            TaskStatus::Done => "done",
            TaskStatus::Dropped => "dropped",
        };
        let line_number = note.content[..task.line.start]
            .bytes()
            .filter(|&b| b == b'\n')
            .count()
            + 1;
        json!({"note_path":self.path(note),"note_title":note.title,"folder":note.folder,
            "is_task_note":note.is_task_note(),"revision":note.revision_hash,
            "marker_start":task.marker.start,"marker_end":task.marker.end,"line_number":line_number,
            "label":task.label,"status":status,"checked":task.checked,"defer":task.defer.map(|d| d.format()),
            "due":task.due.map(|d| d.format()),"is_deferred":task.is_deferred(today),
            "list_id":task.list_id,"reorderable":note.tasks.iter().any(|other| same_list(task, other))})
    }

    fn add_task(&mut self, args: &Value) -> ToolResult {
        let label = required(args, "label")?.trim();
        if label.is_empty() || label.contains(['\r', '\n']) {
            return Err(error("Expected a nonempty single-line task label"));
        }
        let status = task_status(args)?.unwrap_or(TaskStatus::Open);
        let defer = date(args, "defer")?;
        let due = date(args, "due")?;
        let heading = string(args, "heading")?;
        let expected = string(args, "expected_revision")?;
        let date_bytes = usize::from(defer.is_some()) * 17 + usize::from(due.is_some()) * 15;
        // The task marker uses six bytes and the insertion can add three line endings.
        let added_bytes = label.len() + date_bytes + 6 + 6;
        check_size(added_bytes)?;
        let path = if let Some(relative) = string(args, "note_path")? {
            self.find_note(relative)?.path.clone()
        } else {
            self.check_inbox()?;
            self.store.ensure_inbox().map_err(io_error)?
        };
        let note = self.stored_note(&path)?;
        if note.is_private() {
            return Err(error("Note not found"));
        }
        let relative = self.path(note);
        self.find_note(&relative)?;
        check_revision(note, &relative, expected)?;
        check_size(note.revision.len() + added_bytes)?;
        let hash = note.revision_hash.clone();
        let result = self
            .store
            .add_task(&path, Some(&hash), label, status, defer, due, heading);
        let task_index = self.check_write(result, &relative)?;
        let note = self.find_note(&relative)?;
        Ok(json!({"note_path":relative,"revision":note.revision_hash,
            "task":self.task_json(note, &note.tasks[task_index], SimpleDate::today())}))
    }

    fn check_inbox(&self) -> Result<(), Value> {
        // ensure_inbox accepts case variants of both names. Validate them before
        // it can access a linked directory or file.
        let entries = fs::read_dir(&self.store.root).map_err(io_error)?;
        for entry in entries {
            let entry = entry.map_err(io_error)?;
            if !entry.file_name().eq_ignore_ascii_case("Tasks") {
                continue;
            }
            let path = entry.path();
            if is_link(&fs::symlink_metadata(&path).map_err(io_error)?) {
                return Err(error("Folder not allowed"));
            }
            if path.is_dir() {
                for file in fs::read_dir(path).map_err(io_error)? {
                    let file = file.map_err(io_error)?;
                    if file.file_name().eq_ignore_ascii_case("Inbox.md")
                        && is_link(&fs::symlink_metadata(file.path()).map_err(io_error)?)
                    {
                        return Err(error("Note not found"));
                    }
                }
            }
        }
        Ok(())
    }

    fn edit_task(&mut self, name: &str, args: &Value) -> ToolResult {
        let note = self.find_note(required(args, "note_path")?)?;
        let relative = self.path(note);
        check_revision(note, &relative, Some(required(args, "revision")?))?;
        let path = note.path.clone();
        let mut marker = marker_range(args, "marker_start", "marker_end")?
            .ok_or_else(|| error("Expected both marker offsets"))?;
        let index = note
            .tasks
            .iter()
            .position(|task| task.marker == marker)
            .ok_or_else(|| revision_error(&relative, Some(&note.revision_hash)))?;
        let task = &note.tasks[index];
        let revision = Arc::clone(&note.revision);

        if name == "reorder_task" {
            let target = marker_range(args, "target_marker_start", "target_marker_end")?;
            let direction = string(args, "direction")?;
            let partner = match (target, direction) {
                (Some(target), None) => note
                    .tasks
                    .iter()
                    .find(|other| other.marker == target && same_list(task, other)),
                (None, Some("up")) => note.tasks[..index]
                    .iter()
                    .rev()
                    .find(|other| same_list(task, other)),
                (None, Some("down")) => note.tasks[index + 1..]
                    .iter()
                    .find(|other| same_list(task, other)),
                _ => return Err(error("Provide up/down or both target marker offsets")),
            }
            .ok_or_else(|| error("No matching task in the same checklist"))?;
            let growth = swap_growth_bound(note, task, partner);
            check_size(revision.len().saturating_add(growth))?;
            let result = self
                .store
                .swap_tasks(&path, &revision, marker, partner.marker.clone());
            let start = self.check_write(result, &relative)?;
            let note = self.find_note(&relative)?;
            let moved = note
                .tasks
                .iter()
                .find(|task| task.marker.start == start)
                .ok_or_else(|| error("Moved task not found"))?;
            return Ok(json!({"note_path":relative,"revision":note.revision_hash,
                "new_marker_start":start,"new_marker_end":moved.marker.end}));
        }

        let checked = flag(args, "checked")?;
        let status = task_status(args)?.or_else(|| {
            checked.map(|checked| {
                if checked {
                    TaskStatus::Done
                } else {
                    TaskStatus::Open
                }
            })
        });
        let defer = date(args, "defer")?;
        let set_defer = args.get("defer").is_some();
        if status.is_none() && !set_defer {
            return Err(error("Provide status, checked, or defer"));
        }
        let growth = if defer.is_some() && task.defer_tokens.is_empty() {
            17
        } else {
            0
        };
        check_size(revision.len() + growth)?;
        let revision = if let Some(status) = status {
            let result = self
                .store
                .set_task_status(&path, &revision, marker.clone(), status);
            self.check_write(result, &relative)?;
            let note = self.find_note(&relative)?;
            marker = note
                .tasks
                .iter()
                .find(|task| task.marker.start == marker.start)
                .ok_or_else(|| error("Updated task not found"))?
                .marker
                .clone();
            Arc::clone(&note.revision)
        } else {
            revision
        };
        if set_defer {
            let result = self
                .store
                .set_task_defer(&path, &revision, marker.clone(), defer);
            self.check_write(result, &relative)?;
        }
        let note = self.find_note(&relative)?;
        let task = note
            .tasks
            .iter()
            .find(|task| task.marker == marker)
            .ok_or_else(|| error("Updated task not found"))?;
        Ok(
            json!({"note_path":relative,"revision":note.revision_hash,"task":self.task_json(note, task, SimpleDate::today())}),
        )
    }
}

struct NoteFilter<'a> {
    folder: Option<&'a str>,
    tag: Option<&'a str>,
    include_tasks: bool,
}

impl<'a> NoteFilter<'a> {
    fn new(args: &'a Value) -> Result<Self, Value> {
        Ok(Self {
            folder: string(args, "folder")?,
            tag: string(args, "tag")?,
            include_tasks: flag(args, "include_tasks")?.unwrap_or(false),
        })
    }

    fn matches(&self, note: &Note) -> bool {
        (self.include_tasks || !note.is_task_note()) && matches_filter(note, self.folder, self.tag)
    }
}

fn matches_filter(note: &Note, folder: Option<&str>, tag: Option<&str>) -> bool {
    folder.is_none_or(|folder| {
        let folder = folder.replace('\\', "/");
        folder.is_empty()
            || note.folder == folder
            || note
                .folder
                .strip_prefix(&folder)
                .is_some_and(|suffix| suffix.starts_with('/'))
    }) && tag.is_none_or(|tag| {
        note.tags
            .iter()
            .any(|value| value.eq_ignore_ascii_case(tag.trim_start_matches('#')))
    })
}

fn rpc_error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

fn error(message: &str) -> Value {
    json!({"message":message})
}

fn io_error(err: io::Error) -> Value {
    error(&err.to_string())
}

fn revision_error(path: &str, current: Option<&str>) -> Value {
    json!({"error":"REVISION_CONFLICT","message":"The note or task changed on disk.",
        "path":path,"current_revision":current})
}

fn check_revision(note: &Note, path: &str, expected: Option<&str>) -> Result<(), Value> {
    if expected.is_some_and(|revision| revision != note.revision_hash) {
        return Err(revision_error(path, Some(&note.revision_hash)));
    }
    Ok(())
}

fn string<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>, Value> {
    args.get(key)
        .map(|value| {
            value
                .as_str()
                .ok_or_else(|| error(&format!("Expected a string for {key}")))
        })
        .transpose()
}

fn required<'a>(args: &'a Value, key: &str) -> Result<&'a str, Value> {
    string(args, key)?.ok_or_else(|| error(&format!("Missing {key}")))
}

fn flag(args: &Value, key: &str) -> Result<Option<bool>, Value> {
    args.get(key)
        .map(|value| {
            value
                .as_bool()
                .ok_or_else(|| error(&format!("Expected a boolean for {key}")))
        })
        .transpose()
}

fn integer(args: &Value, key: &str) -> Result<Option<usize>, Value> {
    args.get(key)
        .map(|value| {
            value
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(|| error(&format!("Expected a nonnegative integer for {key}")))
        })
        .transpose()
}

fn date(args: &Value, key: &str) -> Result<Option<SimpleDate>, Value> {
    if args[key].is_null() {
        return Ok(None);
    }
    SimpleDate::parse(required(args, key)?)
        .map(Some)
        .ok_or_else(|| error(&format!("Expected YYYY-MM-DD for {key}")))
}

fn task_status(args: &Value) -> Result<Option<TaskStatus>, Value> {
    Ok(match string(args, "status")? {
        Some("open") => Some(TaskStatus::Open),
        Some("done") => Some(TaskStatus::Done),
        Some("dropped") => Some(TaskStatus::Dropped),
        None => None,
        _ => return Err(error("Unknown task status")),
    })
}

fn marker_range(args: &Value, start: &str, end: &str) -> Result<Option<Range<usize>>, Value> {
    match (integer(args, start)?, integer(args, end)?) {
        (Some(start), Some(end)) if start < end => Ok(Some(start..end)),
        (None, None) => Ok(None),
        _ => Err(error("Expected a valid pair of marker offsets")),
    }
}

fn same_list(task: &NoteTask, other: &NoteTask) -> bool {
    task.marker != other.marker
        && task.list_id.is_some()
        && task.list_id == other.list_id
        && task.blockquote_depth == other.blockquote_depth
}

fn swap_growth_bound(note: &Note, task: &NoteTask, partner: &NoteTask) -> usize {
    // Each moved continuation line may gain up to the width of the new prefix.
    // Normalizing tabs to spaces can add up to three bytes per tab.
    let growth = |from: &NoteTask, to: &NoteTask| {
        let prefix = to.marker.start.saturating_sub(to.item.start) * 4 + 1;
        let item = note.content[from.item.clone()].trim_end_matches(['\r', '\n']);
        let lines = item.bytes().filter(|&b| matches!(b, b'\r' | b'\n')).count();
        let tabs = item.bytes().filter(|&b| b == b'\t').count();
        prefix.saturating_mul(lines).saturating_add(3 * tabs)
    };
    // The two slots can each gain a space after the list marker.
    2_usize
        .saturating_add(growth(task, partner))
        .saturating_add(growth(partner, task))
}

fn extension(note: &Note) -> &str {
    note.path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
}

fn modified(note: &Note) -> u64 {
    note.modified
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn check_size(bytes: usize) -> Result<(), Value> {
    if bytes > MAX_WRITE {
        Err(error("Write exceeds 10 MiB"))
    } else {
        Ok(())
    }
}

fn uses_crlf(note: &Note) -> bool {
    note.revision.windows(2).any(|pair| pair == b"\r\n")
}

fn encoded_len(text: &str, crlf: bool) -> usize {
    text.len()
        + if crlf {
            text.as_bytes()
                .iter()
                .enumerate()
                .filter(|&(i, &byte)| byte == b'\n' && (i == 0 || text.as_bytes()[i - 1] != b'\r'))
                .count()
        } else {
            0
        }
}

fn decode_path(path: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(path.len());
    let mut input = path.bytes();
    while let Some(byte) = input.next() {
        if byte == b'%' {
            let hi = (input.next()? as char).to_digit(16)?;
            let lo = (input.next()? as char).to_digit(16)?;
            bytes.push((hi * 16 + lo) as u8);
        } else {
            bytes.push(byte);
        }
    }
    String::from_utf8(bytes).ok()
}

fn is_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    meta.file_type().is_symlink()
}
