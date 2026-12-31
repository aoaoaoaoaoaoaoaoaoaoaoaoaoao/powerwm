; PowerWM Inno Setup installer script
; Build: iscc installer\powerwm.iss

#define MyAppName "PowerWM"
#define MyAppVersion "0.5.3"
#define MyAppPublisher "PowerWM"
#define MyAppURL "https://github.com/aoaoaoaoaoaoaoaoaoaoaoaoaoao/powerwm"
#define MyAppExeName "powerwm.exe"

[Setup]
AppId={{8F3B4D1E-6A2C-4E9B-9B7A-1C5E2D4F8A01}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppPublisher={#MyAppPublisher}
AppPublisherURL={#MyAppURL}
AppSupportURL={#MyAppURL}
DefaultDirName={autopf}\{#MyAppName}
DefaultGroupName={#MyAppName}
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
OutputDir=..\dist
OutputBaseFilename=PowerWM-Setup-{#MyAppVersion}
SetupIconFile=..\resources\assets\icon.ico
UninstallDisplayIcon={app}\{#MyAppExeName}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
CloseApplications=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "startmenu"; Description: "Create a &Start Menu shortcut"; GroupDescription: "Shortcuts:"
Name: "desktop"; Description: "Create a &Desktop shortcut"; GroupDescription: "Shortcuts:"; Flags: unchecked
Name: "autostart"; Description: "Start PowerWM automatically when &Windows starts"; GroupDescription: "Startup:"; Flags: unchecked

[Files]
Source: "..\target\release\powerwm.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\target\release\powerwm-watcher.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\resources\assets\icon.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE.md"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Parameters: "start"; WorkingDir: "{app}"; IconFilename: "{app}\icon.ico"; Tasks: startmenu
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Parameters: "start"; WorkingDir: "{app}"; IconFilename: "{app}\icon.ico"; Tasks: desktop

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "{#MyAppName}"; ValueData: """{app}\{#MyAppExeName}"" start"; Flags: uninsdeletevalue; Tasks: autostart

[Run]
Filename: "{app}\{#MyAppExeName}"; Parameters: "start"; Description: "Launch {#MyAppName} now"; Flags: nowait postinstall skipifsilent

[Code]
procedure StopPowerWM();
var
  ResultCode: Integer;
begin
  if FileExists(ExpandConstant('{app}\powerwm.exe')) then
    Exec(ExpandConstant('{app}\powerwm.exe'), 'command wm-exit', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Sleep(500);
  Exec('taskkill', '/F /IM powerwm.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Exec('taskkill', '/F /IM powerwm-watcher.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  StopPowerWM();
  Result := '';
end;

function InitializeUninstall(): Boolean;
begin
  StopPowerWM();
  Result := True;
end;
