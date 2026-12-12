; RadREC setup (Inno Setup 6). Build the app first, then compile this file:
;   cargo build --release -p rc-app
;   ISCC.exe installer\radrec.iss        -> out\release\RadREC-Setup-<version>.exe
; radrec.ico is a copy of the icon the app's build script makes (target\release\build\rc-app\*\out\app.ico).

#define Exe "..\target\release\RadREC.exe"
; The version comes from the exe (the workspace Cargo.toml), so the setup is never mislabelled.
#define Version GetStringFileInfo(Exe, "ProductVersion")

[Setup]
AppId={{6F0B1A52-3C3E-4D0B-9E0A-7C2B8D51A9E4}
AppName=RadREC
AppVersion={#Version}
AppPublisher=Eldrova
AppPublisherURL=https://github.com/eldrova/radrec
; Per user, no administrator rights: the app never needs them either.
PrivilegesRequired=lowest
DefaultDirName={localappdata}\Programs\RadREC
DisableProgramGroupPage=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
; Windows 11: borderless monitor capture needs it.
MinVersion=10.0.22000
OutputDir=..\out\release
OutputBaseFilename=RadREC-Setup-{#Version}
VersionInfoVersion={#Version}
SetupIconFile=radrec.ico
UninstallDisplayIcon={app}\RadREC.exe
UninstallDisplayName=RadREC
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
; Restart Manager cannot close a tray application; the code below asks RadREC to quit.
CloseApplications=no

[Files]
Source: "{#Exe}"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\RadREC"; Filename: "{app}\RadREC.exe"

[Run]
Filename: "{app}\RadREC.exe"; Description: "Start RadREC"; Flags: nowait postinstall skipifsilent

[UninstallDelete]
; Settings and logs. Clips and recordings are in the folder the user chose and are never touched.
Type: filesandordirs; Name: "{userappdata}\RadREC"
Type: filesandordirs; Name: "{localappdata}\RadREC"

[Code]
// A running RadREC keeps its exe locked: ask it to quit (a running recording is finished and
// saved), wait for it, and end what is still open (an editor window has no quit command).
procedure StopRadREC();
var
  Code, I: Integer;
  Exe: String;
begin
  Exe := ExpandConstant('{app}\RadREC.exe');
  if not FileExists(Exe) then
    exit;
  Exec(Exe, '--quit', '', SW_HIDE, ewWaitUntilTerminated, Code);
  for I := 1 to 40 do
  begin
    if not CheckForMutexes('Local\RadREC.Background,Local\RadREC.Settings') then
      break;
    Sleep(250);
  end;
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM RadREC.exe', '', SW_HIDE, ewWaitUntilTerminated, Code);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  StopRadREC();
  Result := '';
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then
    StopRadREC();
  // The app writes its "Start with Windows" entry itself, so Setup has to remove it by hand.
  if CurUninstallStep = usPostUninstall then
    RegDeleteValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run', 'RadREC');
end;
