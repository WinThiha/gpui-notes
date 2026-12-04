# gpui-notes

A fast plain-text note taker for Windows, built with Rust and [GPUI](https://gpui.rs) (through [gpui-kit](https://github.com/longbridge/gpui-kit)).

Notes are ordinary `.md` and `.txt` files in a folder, so they stay readable in any other editor. The app adds what a plain editor lacks: folders, tags, instant search across every note, and markdown preview.

## Install

You need Windows 10 or 11. Nothing else has to be installed first, and no administrator rights are needed.

1. Download **Notes-Setup.exe** from the [latest release](https://github.com/WinThiha/gpui-notes/releases/latest) and open it.
2. Select **Add a Start menu shortcut (Ctrl+Alt+N)** if you want the shortcut and hotkey. Select **Start Notes minimized when Windows starts** to launch Notes when you sign in. Both options are off by default on a fresh install.
3. Choose **Install**, then **Finish** to launch Notes. You can also open `%LOCALAPPDATA%\Programs\Notes\notes.exe` directly.

Notes checks for new releases on startup (and via **Check updates** at the bottom of the sidebar). When an update is available, click **Update** to download, verify its SHA-256 checksum, and restart automatically — or close Notes and run the newer setup wizard manually. To uninstall, open Windows **Settings → Apps**, find **Notes**, and choose **Uninstall**. Your note files are kept.

For the portable version, download **notes.exe** from the same release and open it directly.

### First steps

- Your notes are plain files in `Documents\Notes`. The folder is created the first time you start the app.
- **Ctrl+N** makes a note. Typing is saved automatically.
- **Ctrl+P** finds a note by its title or by any text inside it.
- **Ctrl+O** brings in `.md` and `.txt` files you already have. You can also drag them from Explorer into the window.
- Right-click a note or a folder to move, copy, rename or delete it.
- With the Start menu shortcut enabled, press **Ctrl+Alt+N** to open Notes or use the re-launch action you set in Settings.

### Options and removal

For a PowerShell installation, save and run [install.ps1](install.ps1). The script supports these options.

| Command | What it does |
|---|---|
| `.\install.ps1 -Hotkey 'Ctrl+Alt+J'` | Use another shortcut key (`-Hotkey ''` for none) |
| `.\install.ps1 -Startup` | Start Notes minimized when Windows starts |
| `.\install.ps1 -McpClients detected` | Register `notes-mcp` in detected AI clients (or pass a list like `claude-desktop,cursor`) |
| `.\install.ps1 -McpReadOnly` | Combine with `-McpClients` to register `notes-mcp` with `--read-only` |
| `.\install.ps1 -Uninstall` | Remove the app, its shortcut and its Windows startup entry. Your notes are kept. |
| `.\install.ps1 -Build` | Build from the source folder and install that (see [Build](#build)) |

### Command line

| Command | What it does |
|---|---|
| `notes.exe D:\MyNotes` | Open a different folder of `.md` / `.txt` files. Quote paths with spaces. |
| `notes.exe --minimized` | Start Notes minimized |
| `notes.exe --no-tray` | Start Notes with the tray disabled for this launch |
| `notes.exe --quit` | Quit Notes for the selected folder |
| `notes.exe --quit-all` | Quit all running Notes instances |

## AI Agent / MCP Support

`notes-mcp.exe` is a local MCP server that clients launch over standard input and output. The Windows installer places it next to `notes.exe` and offers optional checkboxes under **AI / MCP integrations** to register it automatically. It is also available as a standalone release asset.

Supported clients: `claude-desktop`, `claude-code`, `cursor`, `antigravity`, `codex`, and `opencode`.

### Quick setup

```powershell
$notesMcp = Join-Path $env:LOCALAPPDATA 'Programs\Notes\notes-mcp.exe'

# See which clients are detected or already configured
& $notesMcp --list-clients

# Register in all detected clients (read-write by default)
& $notesMcp --install detected

# Or pick specific clients, a custom folder, or read-only mode
& $notesMcp --install claude-desktop,cursor,codex --root 'D:\My Notes' --read-only

# Remove the registration later
& $notesMcp --uninstall claude-desktop
```

### Manual configuration

- `--root "D:\My Notes"` selects the notes folder. Use the same folder you open in Notes.
- `--read-only` limits MCP clients to read operations. Omit it to allow writes.
- `--print-config` prints the JSON configuration for the selected executable, folder, and mode.

```powershell
$notesMcp = Join-Path $env:LOCALAPPDATA 'Programs\Notes\notes-mcp.exe'
& $notesMcp --root 'D:\My Notes' --read-only --print-config
```

Merge the printed `mcpServers.notes` entry into your client's config, or register in Claude Code with:

```powershell
claude mcp add --transport stdio notes -- "$notesMcp" --root 'D:\My Notes' --read-only
```

MCP excludes notes in the `Private/` folder and notes tagged `#private`. The GUI reloads external changes, including changes made through MCP, and updates open Markdown previews. If a note changes on disk while you have unsaved edits, autosave pauses and you can choose **Reload from disk**, **Overwrite disk**, or **Save copy**.

## System tray and background mode

Notes can stay in the background when you minimize or close its window. Click the tray icon to show Notes or use the click action you set in Settings. Right-click the tray icon for **Show/Hide**, **New Note**, **Settings**, **Start with Windows**, and **Quit**.

Press **Ctrl+,** or select **Settings** in the sidebar to open the Settings dialog. You can configure tray mode, what Close (X) and Minimize (_) do, what clicking the tray icon does, what happens when you re-launch Notes with the shortcut, and whether Notes starts with Windows.

## Features

- **One find box** (Ctrl+P): type a title or any text. Notes containing the words come first with the matching line; choosing one opens the note at the match. The box above the note list only filters that list.
- **Folders**: subfolders of the notes folder show up as a tree in the sidebar. Right-click a folder to rename it, delete it, add a note or subfolder, or import files into it. Drag a folder onto another to move it.
- **Organise notes**: right-click a note to move it, copy it to another folder, duplicate it or delete it, or drag it onto a folder.
- **Import**: Ctrl+O, or dropping files from Explorer onto the window or a folder, copies existing `.md` / `.txt` files into the selected folder. The originals are left alone.
- **Markdown preview**: Ctrl+Shift+V shows a rendered `.md` note. Click a checkbox to complete or reopen its task.
- **Tasks**: Collect checklist items across notes and jump to their source. See [Using Tasks](#using-tasks).
- **Tags**: write `#tag` anywhere in a note and it appears in the sidebar with a count.
- **VS Code-style editor**: line numbers, find and replace, multiple cursors, line move/copy/delete.
- **Autosave** about half a second after you stop typing. Windows line endings are kept.
- **Hideable panels** and a Zen mode that shows only the text.
- **Settings & custom shortcuts** (`Ctrl+,` or the gear icon at the bottom of the sidebar): configure the default notes folder, startup update check, panel persistence, theme (System / Light / Dark), editor soft wrap, line numbers, font size, autosave delay, and custom keyboard shortcuts (including 2-key chords like `Ctrl+K Z`) with conflict detection. Preferences are saved in `%APPDATA%\Notes\settings.json`.
- **Safe delete**: deleted notes and folders move to a hidden `.trash` folder inside the notes folder.
- **One window per folder**: starting the app again for the same folder uses its existing window.

## Using Tasks

1. In a Markdown or text note, select several lines and choose **Make tasks**. Each nonblank line becomes a checklist item. Existing checkboxes keep their state. With no selection, the command uses the current line. On a blank line, type the task after the new marker.
2. Select **Tasks** below **All notes**. Its sidebar count shows how many tasks are open. The **Open** and **Completed** filters each show their own count.
3. Choose **Done** to complete a task or **Add back** to reopen it. The button stays in place briefly while the row fades, so you can click again to reverse the change.
4. Click the task text to open its source line. Choose **Back to Tasks** to return to the list. From the keyboard, use the arrow keys to select a task, **Alt+Up/Down** (or the row **↑** / **↓** buttons) to reorder open tasks within the same checklist, **Space** to toggle it, and **Enter** to open its source.

## Shortcuts

| Keys | Action |
|---|---|
| Ctrl+, | Open settings |
| Ctrl+P or Ctrl+Shift+F | Find a note by title or text |
| Ctrl+O | Import `.md` / `.txt` files |
| Ctrl+Shift+V | Markdown preview on or off |
| Ctrl+N / Ctrl+Shift+N | New note / new folder |
| Ctrl+Q | Quit |
| Ctrl+B | Show or hide the folder sidebar |
| Ctrl+Alt+B | Show or hide the note list |
| Ctrl+K then Z | Zen mode (text only) |
| F11 | Fullscreen |
| Ctrl+S / Ctrl+W | Save now / close note |
| Ctrl+F / Ctrl+H | Find / replace in the note |
| Ctrl+G | Go to line |
| Ctrl+D | Select word, then add the next occurrence |
| Ctrl+Alt+Up/Down | Add a cursor above/below |
| Alt+Up/Down | Move line up/down |
| Shift+Alt+Up/Down | Copy line up/down |
| Ctrl+Shift+K | Delete line |
| Ctrl+L | Select line |
| Ctrl+Enter / Ctrl+Shift+Enter | Insert line below / above |
| Ctrl+Z / Ctrl+Y | Undo / redo |

## Build

Requires a recent stable Rust toolchain.

```
pwsh -File build.ps1
```

The executables are written to `target\release\notes.exe` and `target\release\notes-mcp.exe`. `pwsh -File install.ps1 -Build` builds and installs both in one step.

The project builds with the GNU toolchain (`x86_64-pc-windows-gnu` plus MinGW), which needs no administrator rights or Visual Studio. With [scoop](https://scoop.sh):

```
scoop install rustup-gnu mingw
```

GPUI compiles its shaders into the executable with `fxc.exe` from the Windows SDK, so the app does not have to compile them at every start. `build.ps1` first builds `tools/fxc.rs`, a small stand-in that uses the compiler DLL shipped with Windows, so the SDK is not needed. With the SDK installed, a plain `cargo build --release` works too.

Merging Conventional Commit PRs to `main` lets Release Please maintain `CHANGELOG.md` and cut releases. The release workflow builds and uploads `Notes-Setup.exe`, `notes.exe`, `notes-mcp.exe`, and `SHA256SUMS.txt`.

## Layout

| File | Purpose |
|---|---|
| `src/main.rs` | Window, panels, workspaces |
| `src/settings.rs` | User preferences schema and `%APPDATA%\Notes\settings.json` persistence |
| `src/settings_ui.rs` | Settings workspace UI and interactive shortcut recorder |
| `src/shortcuts.rs` | Action registry, shortcut validation, conflict detection, and GPUI keybinding sync |
| `src/store.rs` | Reading and writing notes, search, tags, fuzzy title match |
| `src/edit.rs` | Line commands for the editor |
| `src/single.rs` | Brings the open window forward when the app is started again |
| `src/updater.rs` | Checks GitHub Releases, verifies SHA-256, and applies silent/portable updates |
| `assets/`, `build.rs` | The icon and the build script that embeds it (`python assets/make_icon.py assets` redraws it; needs Pillow) |
| `install.ps1` | Downloads or builds the app, adds the Start menu shortcut and shortcut key |
| `build.ps1`, `tools/fxc.rs` | Release build, and the shader compiler stand-in it uses |
