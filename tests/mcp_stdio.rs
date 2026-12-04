use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

use serde_json::{Value, json};

fn mcp_bin() -> PathBuf {
    let raw = env!("CARGO_BIN_EXE_notes-mcp");
    let path = PathBuf::from(raw);
    if path.exists() {
        return path;
    }
    if let Some(rest) = raw.strip_prefix("/mnt/")
        && let Some((drive, tail)) = rest.split_once('/')
        && drive.len() == 1
    {
        let win = PathBuf::from(format!(
            "{}:\\{}",
            drive.to_ascii_uppercase(),
            tail.replace('/', "\\")
        ));
        if win.exists() {
            return win;
        }
    }
    path
}

struct Client {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    id: u64,
}

impl Client {
    fn start(root: &Path, read_only: bool) -> Self {
        let mut cmd = Command::new(mcp_bin());
        cmd.arg("--root").arg(root);
        if read_only {
            cmd.arg("--read-only");
        }
        Self::spawn(cmd)
    }

    fn spawn(mut cmd: Command) -> Self {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            stdout,
            id: 0,
        }
    }

    fn send(&mut self, frame: Value) {
        writeln!(self.stdin, "{frame}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        self.send(json!({"jsonrpc":"2.0","id":self.id,"method":method,"params":params}));
        let mut line = String::new();
        assert_ne!(self.stdout.read_line(&mut line).unwrap(), 0);
        let response: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], self.id);
        response
    }

    fn call(&mut self, name: &str, args: Value, failed: bool) -> Value {
        let response = self.request("tools/call", json!({"name":name,"arguments":args}));
        assert_eq!(response["result"]["isError"], failed, "{response}");
        serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    fn tool(&mut self, name: &str, args: Value) -> Value {
        self.call(name, args, false)
    }

    fn read_resource(&mut self, uri: &str) -> Value {
        let response = self.request("resources/read", json!({"uri":uri}));
        assert!(response.get("error").is_none(), "{response}");
        response["result"]["contents"][0].clone()
    }

    fn resource_json(&mut self, uri: &str) -> Value {
        let resource = self.read_resource(uri);
        assert_eq!(resource["mimeType"], "application/json");
        serde_json::from_str(resource["text"].as_str().unwrap()).unwrap()
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn handshake_and_resources() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("A note.md"), b"# Hello\r\n").unwrap();
    let mut client = Client::start(root.path(), false);
    let init = client.request(
        "initialize",
        json!({"protocolVersion":"2024-11-05",
        "clientInfo":{"name":"test","version":"1"},"capabilities":{}}),
    );
    assert_eq!(init["result"]["protocolVersion"], "2024-11-05");
    assert!(init["result"]["capabilities"]["tools"].is_object());
    assert!(init["result"]["capabilities"]["resources"].is_object());
    client.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
    client.send(json!({"jsonrpc":"2.0","method":"notifications/unused"}));
    assert_eq!(client.request("ping", json!({}))["result"], json!({}));
    let list = client.request("tools/list", json!({}));
    let tools = list["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 11);
    assert!(tools.iter().all(|t| t["inputSchema"]["type"] == "object"
        && t["annotations"]["readOnlyHint"].is_boolean()
        && t["annotations"]["destructiveHint"].is_boolean()
        && t["annotations"]["idempotentHint"].is_boolean()));
    let resources = client.request("resources/list", json!({}));
    assert_eq!(
        resources["result"]["resources"].as_array().unwrap().len(),
        3
    );
    let templates = client.request("resources/templates/list", json!({}));
    assert_eq!(
        templates["result"]["resourceTemplates"][0]["uriTemplate"],
        "notes://note/{path}"
    );
    let note = client.read_resource("notes://note/A%20note.md");
    assert_eq!(note["mimeType"], "text/markdown");
    assert_eq!(note["text"], "# Hello\r\n");
    assert_eq!(client.resource_json("notes://index")["note_count"], 1);

    let mut client = Client::start(root.path(), false);
    let init = client.request("initialize", json!({"protocolVersion":"future"}));
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
}

#[test]
fn note_crud_revision_conflicts_and_disk_sync() {
    let root = tempfile::tempdir().unwrap();
    let mut client = Client::start(root.path(), false);
    let created = client.tool(
        "create_note",
        json!({
        "title":"Plan","folder":"Projects","ext":"txt","content":"Before #plan"}),
    );
    let path = &created["path"];
    assert_eq!(path, "Projects/Plan.txt");
    let read = client.tool("read_note", json!({"path":path}));
    assert_eq!(read["content"], "Before #plan");
    assert_eq!(read["tags"], json!(["plan"]));
    assert_eq!(read["revision"], created["revision"]);
    let updated = client.tool(
        "update_note",
        json!({"path":path,"content":"Draft #plan",
        "expected_revision":read["revision"]}),
    );
    let stale = client.call(
        "patch_note",
        json!({"path":path,"append":"stale",
        "expected_revision":read["revision"]}),
        true,
    );
    assert_eq!(stale["error"], "REVISION_CONFLICT");
    assert_eq!(stale["current_revision"], updated["revision"]);
    let patched = client.tool(
        "patch_note",
        json!({"path":path,"old_text":"Draft","new_text":"Ready",
        "expected_revision":updated["revision"]}),
    );
    client.tool(
        "patch_note",
        json!({"path":path,"append":"Second line",
        "expected_revision":patched["revision"]}),
    );
    let hits = client.tool(
        "search_notes",
        json!({"query":"Second line","folder":"Projects","tag":"plan"}),
    );
    assert_eq!(hits["hits"][0]["snippet"], "Second line");
    let listed = client.tool(
        "list_notes",
        json!({"folder":"Projects","offset":1,"limit":1}),
    );
    assert_eq!(listed, json!({"notes":[],"total":1}));

    fs::write(root.path().join(path.as_str().unwrap()), "External update").unwrap();
    let fresh = client.tool("read_note", json!({"path":path}));
    assert_eq!(fresh["content"], "External update");
    assert_eq!(
        client.read_resource("notes://note/Projects/Plan.txt")["text"],
        "External update"
    );
    let deleted = client.tool(
        "delete_note",
        json!({"path":path,"expected_revision":fresh["revision"]}),
    );
    assert_eq!(deleted, json!({"deleted_path":path,"trashed":true}));
    assert_eq!(
        fs::read_to_string(root.path().join(".trash/Plan.txt")).unwrap(),
        "External update"
    );
    assert!(!root.path().join(path.as_str().unwrap()).exists());
    client.call("read_note", json!({"path":"../outside.md"}), true);
    client.call(
        "create_note",
        json!({"title":"Escape","folder":"../outside"}),
        true,
    );
    client.call(
        "create_note",
        json!({"title":"Large","content":"x".repeat(10 * 1024 * 1024 + 1)}),
        true,
    );
    assert!(!root.path().join("Large.md").exists());
}

#[test]
fn task_mutations_and_status_filters() {
    let root = tempfile::tempdir().unwrap();
    fs::write(
        root.path().join("Planning.md"),
        "# Tasks\n\n- [ ] First\n- [ ] Second\n\n# Notes\n",
    )
    .unwrap();
    let mut client = Client::start(root.path(), false);
    client.tool("create_note", json!({"title":"Inbox","folder":"Tasks"}));
    let inbox = client.tool(
        "add_task",
        json!({"note_path":"Tasks/Inbox.md","label":"Inbox task"}),
    );
    assert_eq!(inbox["note_path"], "Tasks/Inbox.md");
    assert_eq!(inbox["task"]["label"], "Inbox task");
    let listed = client.tool("list_notes", json!({}));
    assert_eq!(listed["total"], 2);

    let added = client.tool(
        "add_task",
        json!({"note_path":"Planning.md","label":"Scheduled",
        "heading":"Tasks","due":"2099-04-05"}),
    );
    assert_eq!(added["task"]["due"], "2099-04-05");
    assert_eq!(client.tool("list_tasks", json!({"status":"open"}))["tasks"].as_array().unwrap().len(), 4);
    assert!(
        fs::read_to_string(root.path().join("Planning.md"))
            .unwrap()
            .find("Scheduled")
            .unwrap()
            < fs::read_to_string(root.path().join("Planning.md"))
                .unwrap()
                .find("# Notes")
                .unwrap()
    );
    let changed = client.tool(
        "update_task",
        json!({"note_path":"Planning.md","revision":added["revision"],
        "marker_start":added["task"]["marker_start"],"marker_end":added["task"]["marker_end"],
        "status":"done"}),
    );
    assert_eq!(changed["task"]["status"], "done");
    assert!(fs::read_to_string(root.path().join("Planning.md"))
        .unwrap().contains("- [x] Scheduled due:2099-04-05"));
    let stale = client.call(
        "update_task",
        json!({"note_path":"Planning.md","revision":added["revision"],
        "marker_start":added["task"]["marker_start"],"marker_end":added["task"]["marker_end"],
        "checked":false}),
        true,
    );
    assert_eq!(stale["current_revision"], changed["revision"]);
    let completed = client.resource_json("notes://tasks/completed");
    assert_eq!(completed["tasks"][0]["label"], "Scheduled");
    assert_eq!(client.tool("list_tasks", json!({"status":"done"}))["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(client.tool("list_tasks", json!({"status":"dropped"}))["tasks"].as_array().unwrap().len(), 0);
    assert_eq!(client.tool("list_tasks", json!({"status":"all"}))["tasks"].as_array().unwrap().len(), 4);

    let open = client.tool("list_tasks", json!({"note_path":"Planning.md"}));
    let first = &open["tasks"][0];
    assert_eq!(first["label"], "First");
    assert_eq!(first["line_number"], 3);
    assert_eq!(first["reorderable"], true);
    let moved = client.tool(
        "reorder_task",
        json!({"note_path":"Planning.md","revision":first["revision"],
        "marker_start":first["marker_start"],"marker_end":first["marker_end"],"direction":"down"}),
    );
    let open = client.tool("list_tasks", json!({"note_path":"Planning.md"}));
    assert_eq!(open["tasks"][0]["label"], "Second");
    assert_eq!(open["tasks"][1]["label"], "First");
    assert_eq!(open["tasks"][1]["marker_start"], moved["new_marker_start"]);
    assert_eq!(open["tasks"][1]["marker_end"], moved["new_marker_end"]);
}

#[test]
fn private_notes_are_hidden_even_after_external_changes() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join("Private/Nested")).unwrap();
    fs::write(
        root.path().join("Private/Nested/Hidden.md"),
        "- [ ] shared #foldersecret\n- [x] Done secret",
    )
    .unwrap();
    fs::write(
        root.path().join("Tagged.md"),
        "- [ ] shared #PRIVATE #tagsecret",
    )
    .unwrap();
    fs::write(root.path().join("Visible.md"), "- [ ] shared #public").unwrap();
    let mut client = Client::start(root.path(), false);
    assert_eq!(client.tool("list_notes", json!({}))["total"], 1);
    assert_eq!(
        client.tool("search_notes", json!({"query":"shared"}))["hits"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        client.tool("list_tasks", json!({"status":"all"}))["tasks"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let index = client.resource_json("notes://index");
    assert_eq!(index["note_count"], 1);
    assert_eq!(index["folders"], json!([]));
    assert_eq!(index["tags"], json!({"public":1}));
    assert_eq!(index["open_tasks"], 1);
    assert_eq!(
        client.resource_json("notes://tasks/open")["tasks"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        client.resource_json("notes://tasks/completed")["tasks"],
        json!([])
    );
    for path in ["Private/Nested/Hidden.md", "Tagged.md", "Missing.md"] {
        assert_eq!(
            client.call("read_note", json!({"path":path}), true)["message"],
            "Note not found"
        );
        assert_eq!(
            client.call(
                "update_note",
                json!({"path":path,"content":"changed",
            "expected_revision":"old"}),
                true
            )["message"],
            "Note not found"
        );
        assert_eq!(
            client.request(
                "resources/read",
                json!({"uri":format!("notes://note/{path}")})
            )["error"]["message"],
            "Resource not found"
        );
    }
    assert_eq!(
        client.call(
            "create_note",
            json!({"folder":"private\\Nested","title":"No"}),
            true
        )["message"],
        "Folder not allowed"
    );
    let created = client.tool("create_note", json!({"title":"Tagged", "content":"New note"}));
    assert_eq!(created["path"], "Tagged 2.md");
    assert_eq!(
        fs::read(root.path().join("Tagged.md")).unwrap(),
        b"- [ ] shared #PRIVATE #tagsecret"
    );
    assert_eq!(
        client.tool("read_note", json!({"path":created["path"]}))["content"],
        "New note"
    );
    fs::write(root.path().join("Visible.md"), "#private").unwrap();
    assert_eq!(client.resource_json("notes://index")["note_count"], 1);
}

#[test]
fn private_tags_are_rejected_before_writing() {
    let root = tempfile::tempdir().unwrap();
    let note = root.path().join("Visible.md");
    fs::write(&note, "Keep #privXYZate").unwrap();
    let mut client = Client::start(root.path(), false);
    let private_label = json!({"note_path":"Visible.md","label":"Hide the note #PRIVATE"});
    assert_eq!(
        client.call("add_task", private_label.clone(), true)["message"],
        "Task labels cannot include #private via MCP"
    );
    client.tool("add_task", json!({"note_path":"Visible.md","label":"Keep this task"}));
    let note_bytes = fs::read(&note).unwrap();
    assert_eq!(
        client.call("add_task", private_label, true)["message"],
        "Task labels cannot include #private via MCP"
    );
    assert_eq!(fs::read(&note).unwrap(), note_bytes);
    assert_eq!(client.tool("list_tasks", json!({}))["tasks"][0]["label"], "Keep this task");

    let revision = client.tool("read_note", json!({"path":"Visible.md"}))["revision"].clone();
    for (tool, args) in [
        ("create_note", json!({"title":"Hidden","content":"#private"})),
        ("update_note", json!({"path":"Visible.md","expected_revision":revision,"content":"#PRIVATE"})),
        ("patch_note", json!({"path":"Visible.md","expected_revision":revision,"append":"#private"})),
        ("patch_note", json!({"path":"Visible.md","expected_revision":revision,"old_text":"XYZ","new_text":""})),
    ] {
        assert_eq!(
            client.call(tool, args, true)["message"],
            "Notes cannot be marked #private via MCP"
        );
    }
    assert_eq!(fs::read(&note).unwrap(), note_bytes);
    assert!(!root.path().join("Hidden.md").exists());
}

#[test]
fn config_uses_one_appdata_directory() {
    let root = tempfile::tempdir().unwrap();
    let roaming = root.path().join("roaming");
    let local = root.path().join("local");
    let profile = root.path().join("profile");
    let fallback = profile.join("Documents/Notes");
    let roaming_notes = root.path().join("Roaming notes");
    let local_notes = root.path().join("Local notes");
    for (dir, title) in [(&fallback, "Fallback"), (&roaming_notes, "Roaming"), (&local_notes, "Local")] {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join(format!("{title}.md")), "").unwrap();
    }
    for (base, notes) in [(&roaming, &roaming_notes), (&local, &local_notes)] {
        fs::create_dir_all(base.join("Notes")).unwrap();
        fs::write(base.join("Notes/settings.json"), json!({"general":{"notes_dir":notes}}).to_string()).unwrap();
    }
    let title = |appdata: Option<&Path>| {
        let mut cmd = Command::new(mcp_bin());
        cmd.env_remove("NOTES_ROOT")
            .env("LOCALAPPDATA", &local)
            .env("USERPROFILE", &profile);
        if let Some(appdata) = appdata {
            cmd.env("APPDATA", appdata);
        } else {
            cmd.env_remove("APPDATA");
        }
        Client::spawn(cmd).tool("list_notes", json!({}))["notes"][0]["title"].clone()
    };
    assert_eq!(title(Some(&roaming)), "Roaming");
    fs::write(roaming.join("Notes/settings.json"), "invalid").unwrap();
    assert_eq!(title(Some(&roaming)), "Fallback");
    assert_eq!(title(None), "Local");
}

#[test]
fn read_only_mode_and_config() {
    let root = tempfile::tempdir().unwrap();
    let mut client = Client::start(root.path(), true);
    let response = client.request("tools/list", json!({}));
    let tools = response["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 4);
    assert!(
        tools
            .iter()
            .all(|tool| tool["annotations"]["readOnlyHint"] == true)
    );
    assert_eq!(
        client.call("create_note", json!({"title":"No"}), true)["message"],
        "Server is in read-only mode"
    );
    assert_eq!(
        client.call("add_task", json!({"label":"No"}), true)["message"],
        "Server is in read-only mode"
    );
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);

    let output = Command::new(mcp_bin())
        .args(["--print-config", "--read-only", "--root"])
        .arg(root.path())
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let config: Value = serde_json::from_slice(&output.stdout).unwrap();
    let server = &config["mcpServers"]["notes"];
    assert!(Path::new(server["command"].as_str().unwrap()).is_absolute());
    assert_eq!(
        server["args"],
        json!(["--root", root.path(), "--read-only"])
    );
}
