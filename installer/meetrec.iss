; Inno Setup script for MeetRec. Build with installer\build.ps1, which passes
; the version from Cargo.toml and prepares the files this script picks up.

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#define AppName "MeetRec"
#define AppExe "meetrec-gui.exe"

[Setup]
; Identifies MeetRec to Windows across versions: never change it, or an
; upgrade would install side by side instead of replacing the old version.
AppId={{6F3B8A52-7C1E-4D0A-9E64-2B5C8D1F7A93}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
VersionInfoVersion={#AppVersion}
; Installs for the current user only, so no administrator password is needed.
PrivilegesRequired=lowest
DefaultDirName={autopf}\{#AppName}
DisableProgramGroupPage=yes
DisableDirPage=auto
UninstallDisplayName={#AppName}
UninstallDisplayIcon={app}\{#AppExe}
SetupIconFile=..\assets\meetrec.ico
WizardStyle=modern
Compression=lzma2/max
SolidCompression=yes
OutputDir=..\dist
OutputBaseFilename=MeetRec-Setup-{#AppVersion}
; 64-bit Windows 10 version 1903 or later (needed for window capture).
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.18362
; If MeetRec is running during an upgrade, offer to close it.
CloseApplications=yes
RestartApplications=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"

[Files]
Source: "..\target\release\meetrec-gui.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\target\release\meetrec.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "ReadMe.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\dist\staging\THIRD-PARTY-NOTICES.txt"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#AppExe}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExe}"; Tasks: desktopicon

[Run]
Filename: "{app}\{#AppExe}"; Description: "{cm:LaunchProgram,{#AppName}}"; Flags: nowait postinstall skipifsilent

; Uninstalling removes the program only. Recordings (Videos\MeetRec) and the
; saved settings (%APPDATA%\MeetRec) belong to the user and are left alone.
