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
        Client::Codex => extract_toml_section_command(&raw, &["mcp_servers", "notes"])
            .as_deref()
            .map(is_notes_mcp_command)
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
    let existing = if path.exists() {
        fs::read_to_string(path)?
    } else {
        String::new()
    };
    if has_toml_section(&existing, &["mcp_servers", "notes"]) {
        let existing_cmd = extract_toml_section_command(&existing, &["mcp_servers", "notes"]);
        if !existing_cmd
            .as_deref()
            .map(is_notes_mcp_command)
            .unwrap_or(false)
        {
            let found = existing_cmd.as_deref().unwrap_or("<unknown>");
            return Err(io::Error::other(format!(
                "Refusing to overwrite existing [mcp_servers.notes] in {} because it belongs to another command ({found})",
                path.display()
            )));
        }
    }
    let (cleaned, _) = remove_toml_section(&existing, &["mcp_servers", "notes"]);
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
    if !has_toml_section(&existing, &["mcp_servers", "notes"]) {
        return Ok(false);
    }
    let existing_cmd = extract_toml_section_command(&existing, &["mcp_servers", "notes"]);
    if !existing_cmd
        .as_deref()
        .map(is_notes_mcp_command)
        .unwrap_or(false)
    {
        let found = existing_cmd.as_deref().unwrap_or("<unknown>");
        return Err(io::Error::other(format!(
            "Refusing to remove existing [mcp_servers.notes] in {} because it belongs to another command ({found})",
            path.display()
        )));
    }
    let (cleaned, removed) = remove_toml_section(&existing, &["mcp_servers", "notes"]);
    if !removed {
        return Ok(false);
    }
    atomic_write(path, cleaned.as_bytes())?;
    Ok(true)
}

fn has_toml_section(content: &str, target: &[&str]) -> bool {
    content
        .lines()
        .any(|line| is_toml_section_header(line, target))
}

fn extract_toml_section_command(content: &str, target: &[&str]) -> Option<String> {
    let mut in_section = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            if !trimmed.starts_with("[[") && is_toml_section_header(trimmed, target) {
                in_section = true;
                continue;
            }
            if in_section {
                in_section = false;
            }
            continue;
        }
        if !in_section || trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((key, val)) = trimmed.split_once('=')
            && parse_toml_key_path(key.trim()).as_deref() == Some(&["command".to_string()])
        {
            return parse_toml_string_value(val.trim());
        }
    }
    None
}

fn remove_toml_section(content: &str, target: &[&str]) -> (String, bool) {
    let mut out = Vec::new();
    let mut skipping = false;
    let mut removed = false;

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && !trimmed.starts_with("[[") {
            if is_toml_section_header(trimmed, target) {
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

fn is_toml_section_header(line: &str, target: &[&str]) -> bool {
    let trimmed = line.trim();
    let Some(rest) = trimmed.strip_prefix('[') else {
        return false;
    };
    if rest.starts_with('[') {
        return false;
    }
    let Some((header, trailing)) = split_toml_table_header(rest) else {
        return false;
    };
    let trailing = trailing.trim();
    if !trailing.is_empty() && !trailing.starts_with('#') {
        return false;
    }
    let Some(segments) = parse_toml_key_path(header) else {
        return false;
    };
    segments.len() == target.len() && segments.iter().zip(target).all(|(a, b)| a == b)
}

fn split_toml_table_header(s: &str) -> Option<(&str, &str)> {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in s.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                ']' => return Some((&s[..idx], &s[idx + 1..])),
                _ => {}
            }
        }
    }
    None
}

fn parse_toml_key_path(raw: &str) -> Option<Vec<String>> {
    let mut segments = Vec::new();
    let mut s = raw.trim();
    if s.is_empty() {
        return None;
    }
    loop {
        s = s.trim_start();
        if s.is_empty() {
            return None;
        }
        let (seg, rest) = if let Some(after_quote) = s.strip_prefix('"') {
            let mut end = None;
            let mut escaped = false;
            for (idx, ch) in after_quote.char_indices() {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    end = Some(idx);
                    break;
                }
            }
            let end = end?;
            let quoted = &s[..=end + 1];
            let unescaped: String = serde_json::from_str(quoted).ok()?;
            (unescaped, &after_quote[end + 1..])
        } else if let Some(after_quote) = s.strip_prefix('\'') {
            let end = after_quote.find('\'')?;
            (after_quote[..end].to_string(), &after_quote[end + 1..])
        } else {
            let end = s
                .find(|c: char| c == '.' || c.is_whitespace())
                .unwrap_or(s.len());
            if end == 0 {
                return None;
            }
            (s[..end].to_string(), &s[end..])
        };
        segments.push(seg);
        let rest = rest.trim_start();
        if rest.is_empty() {
            return Some(segments);
        }
        s = rest.strip_prefix('.')?;
    }
}

fn parse_toml_string_value(val: &str) -> Option<String> {
    if let Some(after_quote) = val.strip_prefix('"') {
        let mut end = None;
        let mut escaped = false;
        for (idx, ch) in after_quote.char_indices() {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                end = Some(idx);
                break;
            }
        }
        let end = end?;
        serde_json::from_str(&val[..=end + 1]).ok()
    } else if let Some(after_quote) = val.strip_prefix('\'') {
        let end = after_quote.find('\'')?;
        Some(after_quote[..end].to_string())
    } else {
        None
    }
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
