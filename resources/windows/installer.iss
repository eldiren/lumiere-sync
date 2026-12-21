; Inno Setup script for the Lumiere Sync installer (Inno Setup 6).
; Build it with script\bundle-windows.cmd, which passes:
;   /DAppVersion=<version from Cargo.toml>   /DAppNumericVersion=<a.b.c.0>
;   /DStageDir=<folder with the files>       /DOutputDir=<dist folder>
;   /DOutputBaseFilename=LumiereSync-<version>-windows-x86_64
;   /DSignToolName=<name> and /S<name>=<command>, only when signing

#ifndef AppVersion
  #error AppVersion is not defined. Build the installer with script\bundle-windows.cmd.
#endif
#ifndef AppNumericVersion
  #error AppNumericVersion is not defined. Build the installer with script\bundle-windows.cmd.
#endif
#ifndef StageDir
  #error StageDir is not defined. Build the installer with script\bundle-windows.cmd.
#endif
#ifndef OutputDir
  #error OutputDir is not defined. Build the installer with script\bundle-windows.cmd.
#endif
#ifndef OutputBaseFilename
  #error OutputBaseFilename is not defined. Build the installer with script\bundle-windows.cmd.
#endif

#define AppName "Lumiere Sync"
#define AppExe "lumiere-sync.exe"
#define AppIcon "lumiere-sync.ico"

[Setup]
; Never change AppId: it is how an update finds the earlier installation.
AppId={{7C0F6A52-3B1E-4D8A-9E57-5A2C1D4F8B36}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher=Lumiere Sync developers
VersionInfoVersion={#AppNumericVersion}
; Per-user installation by default, without administrator rights. The first
; page lets the user choose an installation for all users instead.
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
DefaultDirName={autopf}\{#AppName}
DisableProgramGroupPage=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
LicenseFile={#StageDir}\LICENSE.txt
SetupIconFile={#StageDir}\{#AppIcon}
UninstallDisplayIcon={app}\{#AppIcon}
UninstallDisplayName={#AppName}
OutputDir={#OutputDir}
OutputBaseFilename={#OutputBaseFilename}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
; The "add to PATH" task changes the environment: tell running programs.
ChangesEnvironment=yes
#ifdef SignToolName
SignTool={#SignToolName}
SignedUninstaller=yes
#endif

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "addtopath"; Description: "Add the lsync command line tool to PATH"; GroupDescription: "Command line:"
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
; Everything the bundle script staged: lumiere-sync.exe, lsync.exe,
; lsync-native-host.exe, lsync-storj.exe, the licence, the third-party
; notices, the icon and the packaged browser extension.
Source: "{#StageDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#AppExe}"; IconFilename: "{app}\{#AppIcon}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExe}"; IconFilename: "{app}\{#AppIcon}"; Tasks: desktopicon

[Run]
; Register the native-messaging host for this user's browsers (spec PKG-12).
Filename: "{app}\lsync.exe"; Parameters: "extension register"; Flags: runhidden runasoriginaluser; StatusMsg: "Connecting the browser extension..."
Filename: "{app}\{#AppExe}"; Description: "{cm:LaunchProgram,{#AppName}}"; Flags: nowait postinstall skipifsilent

[UninstallRun]
; Remove that registration again, while lsync.exe still exists.
Filename: "{app}\lsync.exe"; Parameters: "extension unregister"; Flags: runhidden; RunOnceId: "UnregisterNativeMessagingHost"

[Code]
// The optional "add to PATH" task. A per-user installation changes the user's
// PATH, an installation for all users the system PATH. Uninstalling removes
// the entry again.

function EnvRootKey: Integer;
begin
  if IsAdminInstallMode then
    Result := HKEY_LOCAL_MACHINE
  else
    Result := HKEY_CURRENT_USER;
end;

function EnvSubkey: String;
begin
  if IsAdminInstallMode then
    Result := 'SYSTEM\CurrentControlSet\Control\Session Manager\Environment'
  else
    Result := 'Environment';
end;

procedure AddToPath(Dir: String);
var
  Path: String;
begin
  if not RegQueryStringValue(EnvRootKey, EnvSubkey, 'Path', Path) then
    Path := '';
  if Pos(';' + Uppercase(Dir) + ';', ';' + Uppercase(Path) + ';') > 0 then
    exit;
  if (Path <> '') and (Path[Length(Path)] <> ';') then
    Path := Path + ';';
  RegWriteExpandStringValue(EnvRootKey, EnvSubkey, 'Path', Path + Dir);
end;

procedure RemoveFromPath(Dir: String);
var
  Path, Padded: String;
  P: Integer;
begin
  if not RegQueryStringValue(EnvRootKey, EnvSubkey, 'Path', Path) then
    exit;
  Padded := ';' + Path + ';';
  P := Pos(';' + Uppercase(Dir) + ';', Uppercase(Padded));
  if P = 0 then
    exit;
  Delete(Padded, P, Length(Dir) + 1);
  if (Length(Padded) > 0) and (Padded[1] = ';') then
    Delete(Padded, 1, 1);
  if (Length(Padded) > 0) and (Padded[Length(Padded)] = ';') then
    Delete(Padded, Length(Padded), 1);
  RegWriteExpandStringValue(EnvRootKey, EnvSubkey, 'Path', Padded);
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if (CurStep = ssPostInstall) and WizardIsTaskSelected('addtopath') then
    AddToPath(ExpandConstant('{app}'));
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usPostUninstall then
    RemoveFromPath(ExpandConstant('{app}'));
end;
