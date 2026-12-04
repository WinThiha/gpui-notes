use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

use serde_json::{Map, Value, json};
use tempfile::NamedTempFile;
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, Value as TomlValue, value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Client {
    ClaudeDesktop,
    ClaudeCode,
    Cursor,
    Antigravity,
    Codex,
    Opencode,
}

impl Client {
    pub const ALL: [Client; 6] = [
        Client::ClaudeDesktop,
        Client::ClaudeCode,
        Client::Cursor,
        Client::Antigravity,
        Client::Codex,
        Client::Opencode,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Client::ClaudeDesktop => "claude-desktop",
            Client::ClaudeCode => "claude-code",
            Client::Cursor => "cursor",
            Client::Antigravity => "antigravity",
            Client::Codex => "codex",
            Client::Opencode => "opencode",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Client::ClaudeDesktop => "Claude Desktop",
            Client::ClaudeCode => "Claude Code",
            Client::Cursor => "Cursor",
            Client::Antigravity => "Antigravity",
            Client::Codex => "Codex",
            Client::Opencode => "OpenCode",
        }
    }

    pub fn parse(name: &str) -> Option<Client> {
        match name.trim().to_ascii_lowercase().as_str() {
            "claude-desktop" | "claude_desktop" => Some(Client::ClaudeDesktop),
            "claude-code" | "claude_code" => Some(Client::ClaudeCode),
            "cursor" => Some(Client::Cursor),
            "antigravity" => Some(Client::Antigravity),
            "codex" => Some(Client::Codex),
            "opencode" | "open-code" | "open_code" => Some(Client::Opencode),
            _ => None,
        }
    }

    pub fn config_path(self) -> io::Result<PathBuf> {
        match self {
            Client::ClaudeDesktop => {
                let appdata = env_dir("APPDATA")
                    .ok_or_else(|| io::Error::other("APPDATA environment variable is not set"))?;
                Ok(appdata.join("Claude").join("claude_desktop_config.json"))
            }
            Client::ClaudeCode => Ok(home_dir()?.join(".claude.json")),
            Client::Cursor => Ok(home_dir()?.join(".cursor").join("mcp.json")),
            Client::Antigravity => Ok(home_dir()?.join(".gemini").join("config").join("mcp_config.json")),
            Client::Codex => {
                if let Some(codex_home) = env_dir("CODEX_HOME") {
                    Ok(codex_home.join("config.toml"))
                } else {
                    Ok(home_dir()?.join(".codex").join("config.toml"))
                }
            }
            Client::Opencode => Ok(home_dir()?.join(".config").join("opencode").join("opencode.json")),
        }
    }

    pub fn is_detected(self) -> bool {
        let Ok(path) = self.config_path() else {
            return false;
        };
        if path.exists() {
            return true;
        }
        match self {
            Client::ClaudeCode => home_dir().map(|h| h.join(".claude").exists()).unwrap_or(false),
            _ => path.parent().map(|p| p.exists()).unwrap_or(false),
        }
    }

    pub fn is_installed(self) -> bool {
        let Ok(path) = self.config_path() else {
            return false;
        };
        is_installed_at(self, &path)
    }
}

pub fn resolve_clients(specs: &[String]) -> io::Result<Vec<Client>> {
    let mut resolved = Vec::new();
    for raw in specs {
        for token in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            match token.to_ascii_lowercase().as_str() {
                "all" => {
                    for client in Client::ALL {
                        if !resolved.contains(&client) {
                            resolved.push(client);
                        }
                    }
                }
                "detected" => {
                    for client in Client::ALL {
                        if client.is_detected() && !resolved.contains(&client) {
                            resolved.push(client);
                        }
                    }
                }
                _ => {
                    let client = Client::parse(token).ok_or_else(|| {
                        io::Error::other(format!(
                            "Unknown MCP client '{token}'. Supported: claude-desktop, claude-code, cursor, antigravity, codex, opencode, detected, all"
                        ))
                    })?;
                    if !resolved.contains(&client) {
                        resolved.push(client);
                    }
                }
            }
        }
    }
    Ok(resolved)
}

pub fn install_client(client: Client, command: &str, args: &[String]) -> io::Result<PathBuf> {
    let path = client.config_path()?;
    install_to_path(client, &path, command, args)?;
    Ok(path)
}

pub fn uninstall_client(client: Client) -> io::Result<(PathBuf, bool)> {
    let path = client.config_path()?;
    let removed = uninstall_from_path(client, &path)?;
    Ok((path, removed))
}

pub fn install_to_path(client: Client, path: &Path, command: &str, args: &[String]) -> io::Result<()> {
    match client {
        Client::ClaudeDesktop | Client::ClaudeCode | Client::Cursor | Client::Antigravity => {
            install_json_mcp_servers(path, command, args)
        }
        Client::Opencode => install_opencode_json(path, command, args),
        Client::Codex => install_codex_toml(path, command, args),
    }
}

pub fn uninstall_from_path(client: Client, path: &Path) -> io::Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    match client {
        Client::ClaudeDesktop | Client::ClaudeCode | Client::Cursor | Client::Antigravity => {
            uninstall_json_key(path, "mcpServers", "notes")
        }
        Client::Opencode => uninstall_json_key(path, "mcp", "notes"),
        Client::Codex => uninstall_codex_toml(path),
    }
}

pub fn is_installed_at(client: Client, path: &Path) -> bool {
    let Ok(raw) = fs::read_to_string(path) else {
        return false;
    };
    match client {
        Client::ClaudeDesktop | Client::ClaudeCode | Client::Cursor | Client::Antigravity => {
            serde_json::from_str::<Value>(&raw)
                .ok()
                .and_then(|v| {
                    let cmd = v.get("mcpServers")?.get("notes")?.get("command")?.as_str()?;
                    Some(is_notes_mcp_command(cmd))
                })
                .unwrap_or(false)
        }
        Client::Opencode => serde_json::from_str::<Value>(&raw)
            .ok()
            .and_then(|v| {
                let cmd = v
                    .get("mcp")?
                    .get("notes")?
                    .get("command")?
                    .as_array()?
                    .first()?
                    .as_str()?;
                Some(is_notes_mcp_command(cmd))
            })
            .unwrap_or(false),
        Client::Codex => raw
            .parse::<DocumentMut>()
            .ok()
            .and_then(|doc| {
                let cmd = doc
                    .get("mcp_servers")?
                    .as_table_like()?
                    .get("notes")?
                    .as_table_like()?
                    .get("command")?
                    .as_str()?;
                Some(is_notes_mcp_command(cmd))
            })
            .unwrap_or(false),
    }
}

fn is_notes_mcp_command(command: &str) -> bool {
    let file_name = command
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(command)
        .trim();
    file_name.eq_ignore_ascii_case("notes-mcp.exe") || file_name.eq_ignore_ascii_case("notes-mcp")
}

fn ensure_owned_json_entry(
    entry: &Value,
    path: &Path,
    action: &str,
    opencode: bool,
) -> io::Result<()> {
    let cmd = if opencode {
        entry
            .get("command")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(Value::as_str)
    } else {
        entry.get("command").and_then(Value::as_str)
    };
    if cmd.map(is_notes_mcp_command).unwrap_or(false) {
        return Ok(());
    }
    let found = cmd.unwrap_or("<unknown>");
    Err(io::Error::other(format!(
        "Refusing to {action} existing 'notes' MCP entry in {} because it belongs to another command ({found})",
        path.display()
    )))
}

fn install_json_mcp_servers(path: &Path, command: &str, args: &[String]) -> io::Result<()> {
    let mut root = read_json_object(path)?;
    let servers = ensure_object_field(&mut root, "mcpServers")?;
    if let Some(existing) = servers.get("notes") {
        ensure_owned_json_entry(existing, path, "overwrite", false)?;
    }
    servers.insert(
        "notes".into(),
        json!({
            "command": command,
            "args": args,
        }),
    );
    write_json_object(path, &root)
}

fn install_opencode_json(path: &Path, command: &str, args: &[String]) -> io::Result<()> {
    let mut root = read_json_object(path)?;
    let mcp = ensure_object_field(&mut root, "mcp")?;
    if let Some(existing) = mcp.get("notes") {
        ensure_owned_json_entry(existing, path, "overwrite", true)?;
    }
    let mut cmd = Vec::with_capacity(1 + args.len());
    cmd.push(command.to_string());
    cmd.extend(args.iter().cloned());
    mcp.insert(
        "notes".into(),
        json!({
            "type": "local",
            "command": cmd,
            "enabled": true,
        }),
    );
    write_json_object(path, &root)
}

fn uninstall_json_key(path: &Path, section: &str, key: &str) -> io::Result<bool> {
    let mut root = read_json_object(path)?;
    let Some(table) = root.get_mut(section).and_then(Value::as_object_mut) else {
        return Ok(false);
    };
    let Some(existing) = table.get(key) else {
        return Ok(false);
    };
    ensure_owned_json_entry(existing, path, "remove", section == "mcp")?;
    table.remove(key);
    write_json_object(path, &root)?;
    Ok(true)
}

fn install_codex_toml(path: &Path, command: &str, args: &[String]) -> io::Result<()> {
    let mut doc = read_toml_document(path)?;
    if !doc.contains_key("mcp_servers") {
        let mut servers = Table::new();
        servers.set_implicit(true);
        doc.insert("mcp_servers", Item::Table(servers));
    }
    let mut arr = Array::new();
    for arg in args {
        arr.push(arg.as_str());
    }
    match doc.get_mut("mcp_servers") {
        Some(Item::Table(table)) => {
            if let Some(existing) = table.get("notes") {
                ensure_owned_toml_entry(existing, path, "overwrite")?;
            }
            let mut notes = Table::new();
            notes.insert("command", value(command));
            notes.insert("args", value(arr));
            table.insert("notes", Item::Table(notes));
        }
        Some(Item::Value(TomlValue::InlineTable(inline))) => {
            if let Some(existing) = inline.get("notes") {
                ensure_owned_toml_value(existing, path, "overwrite")?;
            }
            let mut notes = InlineTable::new();
            notes.insert("command", TomlValue::from(command));
            notes.insert("args", TomlValue::Array(arr));
            inline.insert("notes", TomlValue::InlineTable(notes));
        }
        _ => {
            return Err(io::Error::other(format!(
                "Expected 'mcp_servers' to be a TOML table in {}",
                path.display()
            )));
        }
    }

    let mut rendered = doc.to_string();
    if !rendered.ends_with('\n') {
        rendered.push('\n');
    }
    atomic_write(path, rendered.as_bytes())
}

fn uninstall_codex_toml(path: &Path) -> io::Result<bool> {
    let mut doc = read_toml_document(path)?;
    let Some(servers) = doc.get_mut("mcp_servers").and_then(Item::as_table_like_mut) else {
        return Ok(false);
    };
    let Some(existing) = servers.get("notes") else {
        return Ok(false);
    };
    ensure_owned_toml_entry(existing, path, "remove")?;
    servers.remove("notes");
    atomic_write(path, doc.to_string().as_bytes())?;
    Ok(true)
}

fn read_toml_document(path: &Path) -> io::Result<DocumentMut> {
    if !path.exists() {
        return Ok(DocumentMut::new());
    }
    let raw = fs::read_to_string(path)?;
    raw.parse::<DocumentMut>()
        .map_err(|err| io::Error::other(format!("Failed to parse {}: {err}", path.display())))
}

fn ensure_owned_toml_entry(entry: &Item, path: &Path, action: &str) -> io::Result<()> {
    let cmd = entry
        .as_table_like()
        .and_then(|table| table.get("command"))
        .and_then(Item::as_str);
    if cmd.map(is_notes_mcp_command).unwrap_or(false) {
        return Ok(());
    }
    let found = cmd.unwrap_or("<unknown>");
    Err(io::Error::other(format!(
        "Refusing to {action} existing [mcp_servers.notes] in {} because it belongs to another command ({found})",
        path.display()
    )))
}

fn ensure_owned_toml_value(entry: &TomlValue, path: &Path, action: &str) -> io::Result<()> {
    let cmd = entry
        .as_inline_table()
        .and_then(|table| table.get("command"))
        .and_then(TomlValue::as_str);
    if cmd.map(is_notes_mcp_command).unwrap_or(false) {
        return Ok(());
    }
    let found = cmd.unwrap_or("<unknown>");
    Err(io::Error::other(format!(
        "Refusing to {action} existing [mcp_servers.notes] in {} because it belongs to another command ({found})",
        path.display()
    )))
}

fn read_json_object(path: &Path) -> io::Result<Map<String, Value>> {
    if !path.exists() {
        return Ok(Map::new());
    }
    let raw = fs::read_to_string(path)?;
    let trimmed = raw.trim().trim_start_matches('\u{feff}');
    if trimmed.is_empty() {
        return Ok(Map::new());
    }
    let value: Value = serde_json::from_str(trimmed).map_err(|err| {
        io::Error::other(format!("Failed to parse {}: {err}", path.display()))
    })?;
    value.as_object().cloned().ok_or_else(|| {
        io::Error::other(format!(
            "Expected a JSON object in {}",
            path.display()
        ))
    })
}

fn ensure_object_field<'a>(
    root: &'a mut Map<String, Value>,
    key: &str,
) -> io::Result<&'a mut Map<String, Value>> {
    if !root.contains_key(key) {
        root.insert(key.into(), Value::Object(Map::new()));
    }
    root.get_mut(key)
        .and_then(Value::as_object_mut)
        .ok_or_else(|| io::Error::other(format!("Expected '{key}' to be a JSON object")))
}

fn write_json_object(path: &Path, root: &Map<String, Value>) -> io::Result<()> {
    let mut rendered = serde_json::to_string_pretty(&Value::Object(root.clone()))
        .map_err(io::Error::other)?;
    rendered.push('\n');
    atomic_write(path, rendered.as_bytes())
}

fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other(format!("Invalid config path: {}", path.display())))?;
    fs::create_dir_all(parent)?;
    let mut tmp = NamedTempFile::new_in(parent)?;
    io::Write::write_all(&mut tmp, bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|err| err.error)?;
    Ok(())
}

fn env_dir(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .filter(|val| !val.is_empty())
        .map(PathBuf::from)
}

fn home_dir() -> io::Result<PathBuf> {
    env_dir("USERPROFILE")
        .or_else(|| env_dir("HOME"))
        .ok_or_else(|| io::Error::other("USERPROFILE / HOME environment variable is not set"))
}
