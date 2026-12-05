; Inno Setup script for the rustOmium Windows installer (x64).
; Build it with packaging\windows\package.ps1 -Installer, which passes the
; defines below. Compiles with Inno Setup 6.3+ and 7.x.
;
;   ISCC /DAppVersion=0.1.0 /DAppVersionNumeric=0.1.0.0 /DSourceDir=<staged dir>
;        /DOutputDir=<dir> /DLicenseFile=<file> /DIconFile=<ico>
;        /DSandboxSid=<AppContainer SID> rustomium.iss

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#ifndef AppVersionNumeric
  #define AppVersionNumeric "0.0.0.0"
#endif
#ifndef SourceDir
  #error SourceDir (the staged portable directory) must be defined
#endif
#ifndef OutputDir
  #define OutputDir "."
#endif
#ifndef LicenseFile
  #define LicenseFile SourceDir + "\LICENSE-MIT"
#endif
#ifndef IconFile
  #define IconFile "..\..\resources\icons\rustomium.ico"
#endif

#define AppName "rustOmium"
#define AppExe "rustomium.exe"
#define ProgId "rustOmiumHTML"
#define ClientKey "Software\Clients\StartMenuInternet\rustOmium"

[Setup]
; Fixed: identifies the product across versions (upgrades, uninstall entry).
AppId={{6B0F3C1E-5A7D-4E2B-9C84-2F1D7A9E3B50}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher=The rustOmium contributors
AppCopyright=Copyright (c) The rustOmium contributors
VersionInfoVersion={#AppVersionNumeric}
VersionInfoProductName={#AppName}
VersionInfoDescription={#AppName} installer
; Per-user install by default (no admin); the first page offers "all users".
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog commandline
DefaultDirName={autopf}\{#AppName}
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
LicenseFile={#LicenseFile}
SetupIconFile={#IconFile}
UninstallDisplayIcon={app}\{#AppExe}
UninstallDisplayName={#AppName}
OutputDir={#OutputDir}
OutputBaseFilename=rustomium-{#AppVersion}-windows-x64-setup
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
; Refresh Explorer after (un)registering the file/URL associations.
ChangesAssociations=yes
CloseApplications=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "registerbrowser"; Description: "Register {#AppName} as a web browser (it can then be chosen as the default browser in Windows Settings)"; GroupDescription: "Integration:"

[Files]
; The staged folder (package.ps1): the executables, DXC (dxcompiler.dll, dxil.dll:
; the D3D12 shader compiler, from fetch-dxc.ps1), README, licences and notices
; (licenses\DirectXShaderCompiler too).
Source: "{#SourceDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[UninstallDelete]
; Diagnostic logs of the uninstalling user (apps/browser/src/crash.rs).
Type: filesandordirs; Name: "{localappdata}\rustOmium\logs"
Type: dirifempty; Name: "{localappdata}\rustOmium"

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#AppExe}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExe}"; Tasks: desktopicon

[Registry]
; HKA is HKCU for per-user installs and HKLM for all-users installs.
; ProgID for documents and URLs opened with rustOmium.
Root: HKA; Subkey: "Software\Classes\{#ProgId}"; ValueType: string; ValueName: ""; ValueData: "{#AppName} HTML Document"; Flags: uninsdeletekey; Tasks: registerbrowser
Root: HKA; Subkey: "Software\Classes\{#ProgId}"; ValueType: string; ValueName: "URL Protocol"; ValueData: ""; Tasks: registerbrowser
Root: HKA; Subkey: "Software\Classes\{#ProgId}\Application"; ValueType: string; ValueName: "ApplicationName"; ValueData: "{#AppName}"; Tasks: registerbrowser
Root: HKA; Subkey: "Software\Classes\{#ProgId}\Application"; ValueType: string; ValueName: "ApplicationIcon"; ValueData: "{app}\{#AppExe},0"; Tasks: registerbrowser
Root: HKA; Subkey: "Software\Classes\{#ProgId}\Application"; ValueType: string; ValueName: "ApplicationCompany"; ValueData: "The rustOmium contributors"; Tasks: registerbrowser
Root: HKA; Subkey: "Software\Classes\{#ProgId}\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\{#AppExe},0"; Tasks: registerbrowser
Root: HKA; Subkey: "Software\Classes\{#ProgId}\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#AppExe}"" ""%1"""; Tasks: registerbrowser
; "Open with" entries for .html/.htm.
Root: HKA; Subkey: "Software\Classes\.html\OpenWithProgids"; ValueType: string; ValueName: "{#ProgId}"; ValueData: ""; Flags: uninsdeletevalue; Tasks: registerbrowser
Root: HKA; Subkey: "Software\Classes\.htm\OpenWithProgids"; ValueType: string; ValueName: "{#ProgId}"; ValueData: ""; Flags: uninsdeletevalue; Tasks: registerbrowser
; Default Programs registration (Settings > Apps > Default apps).
Root: HKA; Subkey: "{#ClientKey}"; ValueType: string; ValueName: ""; ValueData: "{#AppName}"; Flags: uninsdeletekey; Tasks: registerbrowser
Root: HKA; Subkey: "{#ClientKey}\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\{#AppExe},0"; Tasks: registerbrowser
Root: HKA; Subkey: "{#ClientKey}\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#AppExe}"""; Tasks: registerbrowser
Root: HKA; Subkey: "{#ClientKey}\Capabilities"; ValueType: string; ValueName: "ApplicationName"; ValueData: "{#AppName}"; Tasks: registerbrowser
Root: HKA; Subkey: "{#ClientKey}\Capabilities"; ValueType: string; ValueName: "ApplicationDescription"; ValueData: "{#AppName}, an open-source web browser written in Rust"; Tasks: registerbrowser
Root: HKA; Subkey: "{#ClientKey}\Capabilities"; ValueType: string; ValueName: "ApplicationIcon"; ValueData: "{app}\{#AppExe},0"; Tasks: registerbrowser
Root: HKA; Subkey: "{#ClientKey}\Capabilities\FileAssociations"; ValueType: string; ValueName: ".html"; ValueData: "{#ProgId}"; Tasks: registerbrowser
Root: HKA; Subkey: "{#ClientKey}\Capabilities\FileAssociations"; ValueType: string; ValueName: ".htm"; ValueData: "{#ProgId}"; Tasks: registerbrowser
Root: HKA; Subkey: "{#ClientKey}\Capabilities\URLAssociations"; ValueType: string; ValueName: "http"; ValueData: "{#ProgId}"; Tasks: registerbrowser
Root: HKA; Subkey: "{#ClientKey}\Capabilities\URLAssociations"; ValueType: string; ValueName: "https"; ValueData: "{#ProgId}"; Tasks: registerbrowser
Root: HKA; Subkey: "{#ClientKey}\Capabilities\StartMenu"; ValueType: string; ValueName: "StartMenuInternet"; ValueData: "rustOmium"; Tasks: registerbrowser
Root: HKA; Subkey: "Software\RegisteredApplications"; ValueType: string; ValueName: "{#AppName}"; ValueData: "{#ClientKey}\Capabilities"; Flags: uninsdeletevalue; Tasks: registerbrowser

[Run]
; D-16 sandbox: renderers run in an AppContainer, which may only read files
; granted to "ALL APPLICATION PACKAGES" (S-1-15-2-1) or to its own SID. The
; browser grants its SID at runtime, which needs WRITE_DAC on the install
; directory (not available in Program Files without admin rights), so the
; installer grants both, inheritable, on {app}.
#ifdef SandboxSid
Filename: "{sys}\icacls.exe"; Parameters: """{app}"" /grant *S-1-15-2-1:(OI)(CI)(RX) *{#SandboxSid}:(OI)(CI)(RX) /Q"; Flags: runhidden waituntilterminated; StatusMsg: "Granting the sandbox read access..."
#else
Filename: "{sys}\icacls.exe"; Parameters: """{app}"" /grant *S-1-15-2-1:(OI)(CI)(RX) /Q"; Flags: runhidden waituntilterminated; StatusMsg: "Granting the sandbox read access..."
#endif
Filename: "{app}\{#AppExe}"; Description: "{cm:LaunchProgram,{#AppName}}"; Flags: nowait postinstall skipifsilent

[Code]
// The browser creates an AppContainer profile ("rustomium.sandbox.strict")
// for its renderers on first use; remove it for the uninstalling user.
function DeleteAppContainerProfile(Name: String): Integer;
  external 'DeleteAppContainerProfile@userenv.dll stdcall delayload';

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usPostUninstall then
  begin
    try
      DeleteAppContainerProfile('rustomium.sandbox.strict');
    except
      Log('DeleteAppContainerProfile failed: ' + GetExceptionMessage);
    end;
  end;
end;
