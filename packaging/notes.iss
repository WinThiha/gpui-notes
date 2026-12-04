#ifndef AppVersion
  #error Pass the release version with /DAppVersion
#endif

[Setup]
AppId=WinThiha.GpuiNotes
AppName=Notes
AppVersion={#AppVersion}
DefaultDirName={localappdata}\Programs\Notes
DisableDirPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
CloseApplications=yes
RestartApplications=no
UninstallDisplayIcon={app}\notes.exe
SetupIconFile=..\assets\icon.ico
OutputDir=..\target\release
OutputBaseFilename=Notes-Setup

[Tasks]
Name: "startmenu"; Description: "Add a Start menu shortcut (Ctrl+Alt+N)"; Flags: unchecked
Name: "startup"; Description: "Start Notes minimized when Windows starts"; Flags: unchecked
Name: "mcp_claude_desktop"; Description: "Claude Desktop"; GroupDescription: "AI / MCP integrations (optional):"; Flags: unchecked
Name: "mcp_claude_code"; Description: "Claude Code"; GroupDescription: "AI / MCP integrations (optional):"; Flags: unchecked
Name: "mcp_cursor"; Description: "Cursor"; GroupDescription: "AI / MCP integrations (optional):"; Flags: unchecked
Name: "mcp_antigravity"; Description: "Antigravity"; GroupDescription: "AI / MCP integrations (optional):"; Flags: unchecked
Name: "mcp_codex"; Description: "Codex"; GroupDescription: "AI / MCP integrations (optional):"; Flags: unchecked
Name: "mcp_opencode"; Description: "OpenCode"; GroupDescription: "AI / MCP integrations (optional):"; Flags: unchecked
Name: "mcp_readonly"; Description: "Register MCP in read-only mode (block AI edits)"; GroupDescription: "AI / MCP integrations (optional):"; Flags: unchecked

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "GpuiNotes"; ValueData: """{app}\notes.exe"" --minimized"; Flags: uninsdeletevalue; Tasks: startup

[Files]
Source: "..\target\release\notes.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\target\release\notes-mcp.exe"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{userprograms}\Notes"; Filename: "{app}\notes.exe"; WorkingDir: "{app}"; HotKey: "ctrl+alt+n"; Tasks: startmenu

[InstallDelete]
Type: files; Name: "{userprograms}\Notes.lnk"; Check: RemoveOldShortcut

[Run]
Filename: "{app}\notes.exe"; Description: "Launch Notes"; Flags: postinstall nowait skipifsilent
Filename: "{app}\notes.exe"; Parameters: "{code:GetNotesArgs}"; Flags: nowait skipifnotsilent; Check: ShouldRelaunch

[Code]
function SelectedMcpClients: String;
var
  Clients: String;
begin
  Clients := '';
  if WizardIsTaskSelected('mcp_claude_desktop') then
    Clients := Clients + 'claude-desktop,';
  if WizardIsTaskSelected('mcp_claude_code') then
    Clients := Clients + 'claude-code,';
  if WizardIsTaskSelected('mcp_cursor') then
    Clients := Clients + 'cursor,';
  if WizardIsTaskSelected('mcp_antigravity') then
    Clients := Clients + 'antigravity,';
  if WizardIsTaskSelected('mcp_codex') then
    Clients := Clients + 'codex,';
  if WizardIsTaskSelected('mcp_opencode') then
    Clients := Clients + 'opencode,';
  if (Length(Clients) > 0) and (Clients[Length(Clients)] = ',') then
    Delete(Clients, Length(Clients), 1);
  Result := Clients;
end;

function GetMcpInstallArgs: String;
begin
  Result := '--install ' + SelectedMcpClients;
  if WizardIsTaskSelected('mcp_readonly') then
    Result := Result + ' --read-only';
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  McpExe, Args, Clients: String;
  ResultCode: Integer;
begin
  if (CurStep <> ssPostInstall) or WizardSilent then
    Exit;
  Clients := SelectedMcpClients;
  if Clients = '' then
    Exit;
  McpExe := ExpandConstant('{app}\notes-mcp.exe');
  Args := GetMcpInstallArgs;
  if (not Exec(McpExe, Args, ExpandConstant('{app}'), SW_HIDE, ewWaitUntilTerminated, ResultCode)) or
     (ResultCode <> 0) then
  begin
    MsgBox(
      'Notes was installed, but MCP registration did not complete cleanly for one or more selected clients (' + Clients + ').' + #13#10 + #13#10 +
      'Existing client configurations (including read/write settings) may still be active. Run the command below in PowerShell to inspect and retry:' + #13#10 +
      '"' + McpExe + '" ' + Args,
      mbError,
      MB_OK
    );
  end;
end;
function ShouldRelaunch: Boolean;
begin
  Result := CompareText(ExpandConstant('{param:RELAUNCH|0}'), '1') = 0;
end;

function GetNotesArgs(Param: String): String;
var
  Dir: String;
begin
  Dir := ExpandConstant('{param:NOTESDIR|}');
  if Dir <> '' then
    Result := '-- ' + AddQuotes(Dir)
  else
    Result := '';
end;

procedure StopRunningNotes;
var
  ExePath, QuitDir: String;
  ResultCode: Integer;
begin
  ExePath := ExpandConstant('{app}\notes.exe');
  if not FileExists(ExePath) then
    Exit;
  QuitDir := ExpandConstant('{tmp}');
  { Older versions would open --quit-all as a folder. A file blocks that. }
  if SaveStringToFile(QuitDir + '\--quit-all', '--quit-all', False) then
    Exec(ExePath, '--quit-all', QuitDir, SW_HIDE, ewWaitUntilTerminated, ResultCode);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  StopRunningNotes;
  Result := '';
end;

function InitializeUninstall: Boolean;
begin
  StopRunningNotes;
  Result := True;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  RunKey, ExePath, QuotedPath, Command: String;
begin
  if CurUninstallStep <> usUninstall then
    Exit;
  RunKey := 'Software\Microsoft\Windows\CurrentVersion\Run';
  if not RegQueryStringValue(HKCU, RunKey, 'GpuiNotes', Command) then
    Exit;
  ExePath := ExpandConstant('{app}\notes.exe');
  QuotedPath := '"' + ExePath + '"';
  Command := Trim(Command) + ' ';
  if (CompareText(Copy(Command, 1, Length(QuotedPath) + 1), QuotedPath + ' ') = 0) or
     (CompareText(Copy(Command, 1, Length(ExePath) + 1), ExePath + ' ') = 0) then
    RegDeleteValue(HKCU, RunKey, 'GpuiNotes');
end;

function RemoveOldShortcut: Boolean;
var
  LinkPath: String;
  Shell, Link: Variant;
begin
  Result := False;
  LinkPath := ExpandConstant('{userprograms}\Notes.lnk');
  if WizardIsTaskSelected('startmenu') or not FileExists(LinkPath) then
    Exit;
  Shell := CreateOleObject('WScript.Shell');
  Link := Shell.CreateShortcut(LinkPath);
  Result := CompareText(Link.TargetPath, ExpandConstant('{app}\notes.exe')) = 0;
end;
