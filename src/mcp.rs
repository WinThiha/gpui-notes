use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, BufRead, Write},
    path::Path,
    time::UNIX_EPOCH,
};

use serde_json::{Value, json};

use crate::store::{Note, Store, is_private_folder, is_revision_conflict, reject_private_content};

const PROTOCOL: &str = "2025-03-26";
const MAX_WRITE: usize = 10 * 1024 * 1024;
const RESOURCES: [(&str, &str); 1] = [
    ("notes://index", "Vault index"),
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
            {"folder":string,"tag":string,
             "limit":{"type":"integer","minimum":0,"default":100},
             "offset":{"type":"integer","minimum":0,"default":0}}),
        tool!("search_notes", "Search note titles and content.", true, false, true, ["query"],
            {"query":string,"folder":string,"tag":string,"fuzzy_titles":boolean,
             "limit":{"type":"integer","minimum":0,"default":50}}),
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
            let name = note.path.file_name().unwrap_or_default().to_string_lossy();
            if note.folder.is_empty() { name.into_owned() } else { format!("{}/{name}", note.folder) }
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
        let i = self.store.notes.iter().position(|note| {
            note.path.canonicalize().is_ok_and(|path| path == canonical)
        }).ok_or_else(|| error("Note not found"))?;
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
        }
        json!({"note_count":note_count,"folders":folders,"tags":tags})
    }

    fn call(&mut self, name: &str, args: &Value) -> ToolResult {
        match name {
            "list_notes" => self.list_notes(args),
            "search_notes" => self.search_notes(args),
            "read_note" => self.read_note(args),
            "create_note" => self.create_note(args),
            "update_note" | "patch_note" | "delete_note" => self.edit_note(name, args),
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
        let page: Vec<_> = notes
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|note| {
                json!({"path":self.path(note),"title":note.title,"folder":note.folder,
                "ext":extension(note),"tags":note.tags,"modified_unix":modified(note),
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
        let exact = self.store.search(query, None, None);
        let fuzzy_hits = if fuzzy {
            self.store.fuzzy_titles_all(query)
        } else {
            Vec::new()
        };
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
        Ok(
            json!({"path":self.path(note),"title":note.title,"folder":note.folder,
            "content":note.content,"tags":note.tags,
            "modified_unix":modified(note),"revision":note.revision_hash}),
        )
    }

    fn create_note(&mut self, args: &Value) -> ToolResult {
        let folder = string(args, "folder")?.unwrap_or("").replace('\\', "/");
        if self.store.is_private_destination(&folder) {
            return Err(error("Folder not allowed"));
        }
        let title = required(args, "title")?;
        let ext = string(args, "ext")?.unwrap_or("md");
        if !matches!(ext, "md" | "txt") {
            return Err(error("Expected md or txt for ext"));
        }
        let content = string(args, "content")?.unwrap_or("");
        check_size(content.len())?;
        reject_private_content(content).map_err(io_error)?;
        let path = self
            .store
            .create_with_content(&folder, title, ext, content)
            .map_err(io_error)?;
        let note = self.stored_note(&path)?;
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
                reject_private_content(content).map_err(io_error)?;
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
                let hash = expected.unwrap_or(&note.revision_hash).to_owned();
                self.store.delete_checked(&path, &hash)
            }
            _ => unreachable!(),
        };
        self.check_write(result, &relative)?;
        if name == "delete_note" {
            return Ok(json!({"deleted_path":relative,"trashed":true}));
        }
        let note = self.stored_note(&path)?;
        Ok(json!({"path":relative,"revision":note.revision_hash,
            "tags":note.tags.iter().filter(|tag| tag.as_str() != "private").collect::<Vec<_>>()}))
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
        match self.store.resolve_existing_note_rel(path).map_err(io_error)
            .and_then(|disk| self.stored_note(&disk)) {
            Ok(note) if note.is_private() => error("Note not found"),
            Ok(note) => revision_error(path, Some(&note.revision_hash)),
            Err(_) => revision_error(path, None),
        }
    }
}

struct NoteFilter<'a> {
    folder: Option<&'a str>,
    tag: Option<&'a str>,
}

impl<'a> NoteFilter<'a> {
    fn new(args: &'a Value) -> Result<Self, Value> {
        Ok(Self {
            folder: string(args, "folder")?,
            tag: string(args, "tag")?,
        })
    }

    fn matches(&self, note: &Note) -> bool {
        matches_filter(note, self.folder, self.tag)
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
    json!({"error":"REVISION_CONFLICT","message":"The note changed on disk.",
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
