use std::{
    env, fs, io,
    path::{Path, PathBuf},
    process::ExitCode,
};

use notes::{
    mcp::Server,
    mcp_install::{self, Client},
    store::{Store, SyncMount},
};
use serde_json::{Value, json};

const DEFAULT_DRIVE_FOLDER_NAME: &str = "gpui-notes";

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("notes-mcp: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> io::Result<()> {
    let mut args = env::args_os().skip(1);
    let mut root = None;
    let mut read_only = false;
    let mut print_config = false;
    let mut list_clients = false;
    let mut install_clients = Vec::new();
    let mut uninstall_clients = Vec::new();
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--root") => {
                let path = args
                    .next()
                    .filter(|path| !path.is_empty())
                    .ok_or_else(|| io::Error::other("--root requires a path"))?;
                root = Some(PathBuf::from(path));
            }
            Some("--read-only") => read_only = true,
            Some("--print-config") => print_config = true,
            Some("--list-clients") => list_clients = true,
            Some("--install") => {
                let client = args
                    .next()
                    .and_then(|val| val.into_string().ok())
                    .filter(|val| !val.trim().is_empty())
                    .ok_or_else(|| io::Error::other("--install requires a client name (or 'detected' / 'all')"))?;
                install_clients.push(client);
            }
            Some("--uninstall") => {
                let client = args
                    .next()
                    .and_then(|val| val.into_string().ok())
                    .filter(|val| !val.trim().is_empty())
                    .ok_or_else(|| io::Error::other("--uninstall requires a client name (or 'all')"))?;
                uninstall_clients.push(client);
            }
            Some("--help" | "-h") => {
                println!(
                    "Usage: notes-mcp [--root PATH] [--read-only] [--print-config]\n       notes-mcp --install <CLIENT[,...]|detected|all> [--root PATH] [--read-only]\n       notes-mcp --uninstall <CLIENT[,...]|all>\n       notes-mcp --list-clients\n       notes-mcp --help | --version\n\nClients: claude-desktop, claude-code, cursor, antigravity, codex, opencode"
                );
                return Ok(());
            }
            Some("--version" | "-V") => {
                println!("notes-mcp {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            _ => {
                return Err(io::Error::other(format!(
                    "Unknown argument: {}",
                    arg.to_string_lossy()
                )));
            }
        }
    }

    if !install_clients.is_empty() && !uninstall_clients.is_empty() {
        return Err(io::Error::other("Cannot combine --install and --uninstall"));
    }

    if list_clients {
        for client in Client::ALL {
            let status = if client.is_installed() {
                "installed"
            } else if client.is_detected() {
                "detected"
            } else {
                "not found"
            };
            let path = client
                .config_path()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| "(unavailable)".into());
            println!("{:<15} {:<10} {}", client.id(), status, path);
        }
        return Ok(());
    }

    if !install_clients.is_empty() {
        let targets = mcp_install::resolve_clients(&install_clients)?;
        if targets.is_empty() {
            println!("No supported MCP clients detected.");
            return Ok(());
        }
        let (command, server_args) = server_command_and_args(root.as_deref(), read_only)?;
        let mut failed = Vec::new();
        for client in targets {
            match mcp_install::install_client(client, &command, &server_args) {
                Ok(path) => {
                    println!(
                        "Installed notes MCP for {} ({})",
                        client.display_name(),
                        path.display()
                    );
                }
                Err(err) => {
                    eprintln!(
                        "Failed to install notes MCP for {}: {err}",
                        client.display_name()
                    );
                    failed.push(client.id());
                }
            }
        }
        if !failed.is_empty() {
            return Err(io::Error::other(format!(
                "MCP install failed for: {}",
                failed.join(", ")
            )));
        }
        return Ok(());
    }

    if !uninstall_clients.is_empty() {
        let targets = mcp_install::resolve_clients(&uninstall_clients)?;
        let mut failed = Vec::new();
        for client in targets {
            match mcp_install::uninstall_client(client) {
                Ok((path, true)) => {
                    println!(
                        "Removed notes MCP from {} ({})",
                        client.display_name(),
                        path.display()
                    );
                }
                Ok((path, false)) => {
                    println!(
                        "notes MCP was not configured for {} ({})",
                        client.display_name(),
                        path.display()
                    );
                }
                Err(err) => {
                    eprintln!(
                        "Failed to remove notes MCP for {}: {err}",
                        client.display_name()
                    );
                    failed.push(client.id());
                }
            }
        }
        if !failed.is_empty() {
            return Err(io::Error::other(format!(
                "MCP uninstall failed for: {}",
                failed.join(", ")
            )));
        }
        return Ok(());
    }

    if print_config {
        let (command, server_args) = server_command_and_args(root.as_deref(), read_only)?;
        let config = json!({"mcpServers": {"notes": {"command": command, "args": server_args}}});
        println!("{}", serde_json::to_string_pretty(&config)?);
        return Ok(());
    }

    let root = root.or_else(|| {
        env::var_os("NOTES_ROOT").filter(|root| !root.is_empty()).map(PathBuf::from)
    });
    let explicit_root = root.is_some();
    let settings_dir = settings_dir();
    let settings = load_settings(settings_dir.as_deref());
    let root = root
        .or_else(|| default_root(settings.as_ref()))
        .ok_or_else(|| io::Error::other("Set --root or NOTES_ROOT to a notes folder"))?;
    let mounts = if explicit_root {
        Vec::new()
    } else {
        sync_mounts_from_settings(settings.as_ref(), settings_dir.as_deref())
    };
    let store = Store::open_with_mounts(root, mounts)?;
    Server::new(store, read_only).serve(io::stdin().lock(), io::stdout().lock())
}

fn server_command_and_args(
    root: Option<&std::path::Path>,
    read_only: bool,
) -> io::Result<(String, Vec<String>)> {
    let mut args = Vec::new();
    if let Some(root) = root {
        let root = std::path::absolute(root)?;
        args.extend([
            "--root".into(),
            root.into_os_string()
                .into_string()
                .map_err(|_| io::Error::other("--root cannot be represented in JSON"))?,
        ]);
    }
    if read_only {
        args.push("--read-only".into());
    }
    let command = env::current_exe()?
        .into_os_string()
        .into_string()
        .map_err(|_| io::Error::other("Executable path cannot be represented in JSON"))?;
    Ok((command, args))
}

fn settings_dir() -> Option<PathBuf> {
    let base = env::var_os("APPDATA")
        .filter(|base| !base.is_empty())
        .or_else(|| env::var_os("LOCALAPPDATA").filter(|base| !base.is_empty()))?;
    Some(PathBuf::from(base).join("Notes"))
}

fn load_settings(settings_dir: Option<&Path>) -> Option<Value> {
    let path = settings_dir?.join("settings.json");
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn sync_mounts_from_settings(
    settings: Option<&Value>,
    settings_dir: Option<&Path>,
) -> Vec<SyncMount> {
    let Some(settings) = settings else {
        return Vec::new();
    };
    let mut mounts = Vec::new();
    if let Some(mount) = settings["synced_folder"]
        .as_str()
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .and_then(SyncMount::from_path)
    {
        mounts.push(mount);
    }
    let drive = &settings["google_drive"];
    if drive["enabled"].as_bool() == Some(true) {
        let folder_name = drive["folder_name"]
            .as_str()
            .map(str::trim)
            .filter(|name| !name.is_empty() && !name.contains(['/', '\\']))
            .unwrap_or(DEFAULT_DRIVE_FOLDER_NAME);
        let mirror_dir = drive["mirror_dir"]
            .as_str()
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .or_else(|| settings_dir.map(|dir| dir.join("drive-sync").join(folder_name)));
        if let Some(mirror_dir) = mirror_dir {
            mounts.push(SyncMount::new(folder_name, mirror_dir));
        }
    }
    mounts
}

fn default_root(settings: Option<&Value>) -> Option<PathBuf> {
    if let Some(dir) = settings.and_then(|settings| settings["general"]["notes_dir"].as_str())
        .filter(|dir| !dir.is_empty())
    {
        return Some(dir.into());
    }
    env::var_os("USERPROFILE")
        .filter(|home| !home.is_empty())
        .map(|home| PathBuf::from(home).join("Documents").join("Notes"))
}
