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
