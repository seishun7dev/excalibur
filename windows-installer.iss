; Makes dist\Excalibur-Setup.exe with Inno Setup, after cargo build --release -p app.
; It installs for one person: no admin password, and the app can replace itself on an update.
#define Version StringChange(ReadIni(SourcePath + "crates\app\Cargo.toml", "package", "version"), '"', '')

[Setup]
; Never change AppId: Windows finds the installed app by it.
AppId=Excalibur
AppName=Excalibur
AppVersion={#Version}
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
DefaultDirName={localappdata}\Programs\Excalibur
DisableDirPage=yes
DisableProgramGroupPage=yes
WizardStyle=modern
SetupIconFile=crates\app\assets\icon\icon.ico
UninstallDisplayIcon={app}\Excalibur.exe
OutputDir=dist
OutputBaseFilename=Excalibur-Setup

[Files]
Source: "target\release\Excalibur.exe"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{userprograms}\Excalibur"; Filename: "{app}\Excalibur.exe"
Name: "{userdesktop}\Excalibur"; Filename: "{app}\Excalibur.exe"

[Run]
Filename: "{app}\Excalibur.exe"; Description: "Open Excalibur"; Flags: nowait postinstall skipifsilent

[UninstallRun]
; An open app cannot be deleted.
Filename: "{sys}\taskkill.exe"; Parameters: "/f /im Excalibur.exe"; Flags: runhidden; RunOnceId: "Close"

[UninstallDelete]
; The app from before an update (update.rs).
Type: files; Name: "{app}\Excalibur-old.exe"
