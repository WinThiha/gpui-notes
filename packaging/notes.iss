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

[Files]
Source: "..\target\release\notes.exe"; DestDir: "{app}"; Flags: ignoreversion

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
    Result := AddQuotes(Dir)
  else
    Result := '';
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
