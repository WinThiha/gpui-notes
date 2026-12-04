use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

use serde_json::{Map, Value, json};
use tempfile::NamedTempFile;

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
                .and_then(|v| v.get("mcpServers")?.get("notes").map(|_| true))
                .unwrap_or(false)
        }
        Client::Opencode => serde_json::from_str::<Value>(&raw)
            .ok()
            .and_then(|v| v.get("mcp")?.get("notes").map(|_| true))
            .unwrap_or(false),
        Client::Codex => raw.lines().any(|line| is_toml_section_header(line, "mcp_servers.notes")),
    }
}

fn install_json_mcp_servers(path: &Path, command: &str, args: &[String]) -> io::Result<()> {
    let mut root = read_json_object(path)?;
    let servers = ensure_object_field(&mut root, "mcpServers")?;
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
    if table.remove(key).is_none() {
        return Ok(false);
    }
    write_json_object(path, &root)?;
    Ok(true)
}

fn install_codex_toml(path: &Path, command: &str, args: &[String]) -> io::Result<()> {
    let existing = if path.exists() {
        fs::read_to_string(path)?
    } else {
        String::new()
    };
    let (cleaned, _) = remove_toml_section(&existing, "mcp_servers.notes");
    let mut out = cleaned.trim_end().to_string();
    if !out.is_empty() {
        out.push_str("\n\n");
    }
    let command_toml = serde_json::to_string(command).map_err(io::Error::other)?;
    let args_toml = args
        .iter()
        .map(|arg| serde_json::to_string(arg).map_err(io::Error::other))
        .collect::<io::Result<Vec<_>>>()?
        .join(", ");
    out.push_str(&format!(
        "[mcp_servers.notes]\ncommand = {command_toml}\nargs = [{args_toml}]\n"
    ));
    atomic_write(path, out.as_bytes())
}

fn uninstall_codex_toml(path: &Path) -> io::Result<bool> {
    let existing = fs::read_to_string(path)?;
    let (cleaned, removed) = remove_toml_section(&existing, "mcp_servers.notes");
    if !removed {
        return Ok(false);
    }
    atomic_write(path, cleaned.as_bytes())?;
    Ok(true)
}

fn remove_toml_section(content: &str, section_name: &str) -> (String, bool) {
    let mut out = Vec::new();
    let mut skipping = false;
    let mut removed = false;

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && !trimmed.starts_with("[[") {
            if is_toml_section_header(trimmed, section_name) {
                skipping = true;
                removed = true;
                continue;
            }
            if skipping {
                skipping = false;
            }
        } else if trimmed.starts_with("[[") && skipping {
            skipping = false;
        }
        if !skipping {
            out.push(line);
        }
    }

    let mut joined = out.join("\n");
    if !joined.is_empty() && content.ends_with('\n') {
        joined.push('\n');
    }
    (joined, removed)
}

fn is_toml_section_header(line: &str, section_name: &str) -> bool {
    let trimmed = line.trim();
    let Some(rest) = trimmed.strip_prefix('[') else {
        return false;
    };
    let Some(end) = rest.find(']') else {
        return false;
    };
    let header = rest[..end].trim();
    let trailing = rest[end + 1..].trim();
    header == section_name && (trailing.is_empty() || trailing.starts_with('#'))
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
