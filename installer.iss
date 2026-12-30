; --- GameCue (was Twitch Game Changer) installer (Inno Setup 6, free: https://jrsoftware.org/isinfo.php) ---
;
; Build the app first:   cargo build --release   (in app\, see README)
; Then compile this file in Inno Setup (or:  iscc installer.iss). The version is read from app\Cargo.toml.
;
; - Installs for the current user by default: no admin / UAC prompt, and silent
;   auto-updates just work. People can still pick "all users" on the first page.
; - Upgrading from 1.0 and Twitch Game Changer keeps working: Setup reuses the previous install mode/folder.
; - Only ever closes GameCue itself - never other programs.

#define MyAppName "GameCue"
#define OldAppName "Twitch Game Changer"
; The version comes from app\Cargo.toml, so a local build can never carry a stale number.
; The release workflow passes /DMyAppVersion=... itself, which skips this.
#ifndef MyAppVersion
  #define MyAppVersion ReadIni(AddBackslash(SourcePath) + "app\Cargo.toml", "package", "version", "")
  #define MyAppVersion StringChange(MyAppVersion, '"', "")
  #if MyAppVersion == ""
    #error Couldn't read the version from app\Cargo.toml
  #endif
#endif
#define MyAppPublisher "M84T1"
#define MyAppURL "https://github.com/abdullah-alk/gamecue"
#define MyAppExeName "GameCue.exe"
#define OldAppExeName "TwitchGameChanger.exe"

[Setup]
; Same AppId as Twitch Game Changer, so GameCue replaces it instead of installing twice
AppId={{A1B2C3D4-E5F6-7890-ABCD-EF1234567890}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
AppPublisher={#MyAppPublisher}
AppPublisherURL={#MyAppURL}
AppSupportURL={#MyAppURL}/issues
AppUpdatesURL={#MyAppURL}/releases
DefaultDirName={autopf}\GameCue
DefaultGroupName={#MyAppName}
; an upgrade would otherwise keep using the old name's Start menu folder
UsePreviousGroup=no
DisableProgramGroupPage=yes
AllowNoIcons=yes
; per-user install by default; "all users" still offered in a dialog
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog commandline
UsePreviousPrivileges=yes
OutputDir=Output
; the app's auto-updater looks for exactly this name (INSTALLER_ASSET)
OutputBaseFilename=GameCueInstaller
SetupIconFile=Gamecue.ico
UninstallDisplayIcon={app}\{#MyAppExeName}
UninstallDisplayName={#MyAppName}
; Not ultra64: that build is flagged by Microsoft Defender's machine-learning check (Bearfoos.A!ml)
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
WizardSizePercent=110
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
VersionInfoVersion={#MyAppVersion}
VersionInfoCompany={#MyAppPublisher}
VersionInfoDescription={#MyAppName} Setup
VersionInfoProductName={#MyAppName}
VersionInfoProductVersion={#MyAppVersion}
; close the running app (via Windows Restart Manager) and start it again after updating
CloseApplications=yes
CloseApplicationsFilter={#MyAppExeName}
RestartApplications=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "Create a &desktop shortcut"; GroupDescription: "Shortcuts:"
Name: "startupicon"; Description: "Start automatically with &Windows (recommended)"; GroupDescription: "Startup:"

[InstallDelete]
; remove leftovers from older versions (1.0 was a folder of files, 1.1 is a single exe)
Type: files; Name: "{app}\TwitchGameChangerInstaller_Update.exe"
Type: filesandordirs; Name: "{app}\_internal"
Type: files; Name: "{app}\icon.ico"
Type: files; Name: "{app}\{#OldAppExeName}"
; shortcuts under the old name (new ones are made below)
Type: files; Name: "{autostartup}\{#OldAppName}.lnk"
Type: files; Name: "{autodesktop}\{#OldAppName}.lnk"
Type: files; Name: "{autoprograms}\{#OldAppName}\{#OldAppName}.lnk"
Type: dirifempty; Name: "{autoprograms}\{#OldAppName}"

[Files]
Source: "app\target\release\{#MyAppExeName}"; DestDir: "{app}"; Flags: ignoreversion
; Microsoft's small WebView2 setup, only used on PCs that don't have it (Windows 11 always does)
Source: "app\redist\MicrosoftEdgeWebview2Setup.exe"; DestDir: "{tmp}"; Flags: deleteafterinstall; Check: NeedsWebView2
Source: "Gamecue.ico"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; IconFilename: "{app}\Gamecue.ico"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; IconFilename: "{app}\Gamecue.ico"; Tasks: desktopicon
Name: "{autostartup}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Parameters: "--startup"; Tasks: startupicon

[Run]
Filename: "{tmp}\MicrosoftEdgeWebview2Setup.exe"; Parameters: "/silent /install"; StatusMsg: "Installing Microsoft WebView2..."; Check: NeedsWebView2
; after a silent update (the app started it) the app comes back by itself
Filename: "{app}\{#MyAppExeName}"; Flags: nowait; Check: WizardSilent
Filename: "{app}\{#MyAppExeName}"; Description: "Open {#MyAppName} now"; Flags: nowait postinstall skipifsilent

[UninstallRun]
Filename: "{cmd}"; Parameters: "/C taskkill /IM {#MyAppExeName} /F"; Flags: runhidden; RunOnceId: "StopApp"

[UninstallDelete]
; the window's cache; games, settings and sign-ins are asked about below
Type: filesandordirs; Name: "{localappdata}\GameCue"

[Registry]
; the app registers its name and icon for notifications here
Root: HKCU; Subkey: "Software\Classes\AppUserModelId\M84T1.GameCue"; Flags: uninsdeletekey dontcreatekey

[Code]
function NeedsWebView2: Boolean;
var
  V, Key: String;
begin
  Key := 'Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}';
  Result := not ((RegQueryStringValue(HKLM, 'SOFTWARE\WOW6432Node\' + Key, 'pv', V) or RegQueryStringValue(HKCU, 'Software\' + Key, 'pv', V))
                 and (V <> '') and (V <> '0.0.0.0'));
end;

// Make sure the app isn't running before files are replaced. Only our own exe (new or old name) is
// touched; Restart Manager (CloseApplications above) normally handles this already.
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  ResultCode: Integer;
begin
  Result := '';
  Exec(ExpandConstant('{cmd}'), '/C taskkill /IM {#MyAppExeName} & taskkill /IM {#OldAppExeName}', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Sleep(800);
  Exec(ExpandConstant('{cmd}'), '/C taskkill /IM {#MyAppExeName} /F & taskkill /IM {#OldAppExeName} /F', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
end;

// Ask before deleting the user's games, settings and sign-ins.
procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  DataDir: String;
begin
  if CurUninstallStep = usPostUninstall then
  begin
    DataDir := ExpandConstant('{userappdata}\TwitchGameChanger');
    // silent uninstalls always keep the data
    if DirExists(DataDir) and (not UninstallSilent) then
      if MsgBox('Also delete your game library, settings and sign-ins?' + #13#10 + #13#10 +
                'Choose No to keep them for a future reinstall.', mbConfirmation, MB_YESNO or MB_DEFBUTTON2) = IDYES then
        DelTree(DataDir, True, True, True);
  end;
end;
