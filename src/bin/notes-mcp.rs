use std::{env, fs, io, path::PathBuf, process::ExitCode};

use notes::{mcp::Server, store::Store};
use serde_json::{Value, json};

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
            Some("--help" | "-h") => {
                println!(
                    "Usage: notes-mcp [--root PATH] [--read-only] [--print-config]\n       notes-mcp --help | --version"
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

    if print_config {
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
        let command = env::current_exe()?;
        let config = json!({"mcpServers": {"notes": {"command": command.to_str()
            .ok_or_else(|| io::Error::other("Executable path cannot be represented in JSON"))?,
            "args": args}}});
        println!("{}", serde_json::to_string_pretty(&config)?);
        return Ok(());
    }

    let root = root
        .or_else(default_root)
        .ok_or_else(|| io::Error::other("Set --root or NOTES_ROOT to a notes folder"))?;
    let store = Store::open(root)?;
    Server::new(store, read_only).serve(io::stdin().lock(), io::stdout().lock())
}

fn default_root() -> Option<PathBuf> {
    if let Some(root) = env::var_os("NOTES_ROOT").filter(|root| !root.is_empty()) {
        return Some(root.into());
    }
    for variable in ["APPDATA", "LOCALAPPDATA"] {
        let Some(base) = env::var_os(variable).filter(|base| !base.is_empty()) else {
            continue;
        };
        let path = PathBuf::from(base).join("Notes").join("settings.json");
        let Ok(raw) = fs::read(path) else { continue };
        let Ok(settings) = serde_json::from_slice::<Value>(&raw) else {
            continue;
        };
        if let Some(dir) = settings["general"]["notes_dir"]
            .as_str()
            .filter(|dir| !dir.is_empty())
        {
            return Some(dir.into());
        }
    }
    env::var_os("USERPROFILE")
        .filter(|home| !home.is_empty())
        .map(|home| PathBuf::from(home).join("Documents").join("Notes"))
}
