; Builds QuickFind-Setup.exe with Inno Setup (https://jrsoftware.org/isinfo.php)
[Setup]
AppId={{6E0B6C1D-6C0B-4B5E-9C55-0B0B7F1D9A42}
AppName=QuickFind
AppVersion=1.0.0
AppPublisher=QuickFind
DefaultDirName={localappdata}\Programs\QuickFind
PrivilegesRequired=lowest
DisableDirPage=yes
DisableProgramGroupPage=yes
ArchitecturesAllowed=x64compatible
OutputDir=target
OutputBaseFilename=QuickFind-Setup
SetupIconFile=icon.ico
UninstallDisplayIcon={app}\icon.ico
WizardStyle=modern
Compression=lzma2
SolidCompression=yes
CloseApplications=no

[Tasks]
Name: startup; Description: "Start with Windows, so results are always up to date (recommended)"
Name: desktop; Description: "Add a desktop shortcut"; Flags: unchecked

[Files]
Source: "target\release\quickfind.exe"; DestDir: "{app}"; DestName: "QuickFind.exe"; Flags: ignoreversion
Source: "icon.ico"; DestDir: "{app}"

[Icons]
Name: "{userprograms}\QuickFind"; Filename: "{app}\QuickFind.exe"; IconFilename: "{app}\icon.ico"
Name: "{userdesktop}\QuickFind"; Filename: "{app}\QuickFind.exe"; IconFilename: "{app}\icon.ico"; Tasks: desktop

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "QuickFind"; ValueData: """{app}\QuickFind.exe"" --background"; Tasks: startup; Flags: uninsdeletevalue

[Run]
Filename: "{app}\QuickFind.exe"; Description: "Open QuickFind now"; Flags: nowait postinstall

[UninstallRun]
Filename: "{app}\QuickFind.exe"; Parameters: "--quit"; RunOnceId: "quit"

[UninstallDelete]
Type: filesandordirs; Name: "{localappdata}\QuickFind"

[Code]
// Close a running copy first, so an update can replace it.
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Code: Integer;
begin
  Exec(ExpandConstant('{app}\QuickFind.exe'), '--quit', '', SW_HIDE, ewWaitUntilTerminated, Code);
  Result := '';
end;
