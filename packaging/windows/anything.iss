; Inno Setup script for the Windows installer. Built by .github/workflows/release.yml:
;   iscc /DAppVersion=X.Y.Z /DSourceExe=path\to\Anything.exe /DOutputDir=dist packaging\windows\anything.iss

#ifndef AppVersion
  #error AppVersion must be defined (/DAppVersion=X.Y.Z)
#endif
#ifndef SourceExe
  #define SourceExe "..\..\target\release\Anything.exe"
#endif
#ifndef OutputDir
  #define OutputDir "..\..\dist"
#endif

[Setup]
; The AppId identifies Anything for upgrades and uninstall; never change it.
AppId={{6F1C8A52-3D4B-4E8F-9A71-2B5C0D9E4F13}
AppName=Anything
AppVersion={#AppVersion}
AppVerName=Anything {#AppVersion}
AppPublisher=Pierruno
AppPublisherURL=https://pierruno.dev/
AppSupportURL=https://github.com/PierrunoYT/Anything/issues
AppUpdatesURL=https://github.com/PierrunoYT/Anything/releases
DefaultDirName={autopf}\Anything
DefaultGroupName=Anything
DisableProgramGroupPage=yes
; Installs for the current user without a UAC prompt; the first page offers all users instead.
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
LicenseFile=..\..\LICENSE
SetupIconFile=..\..\assets\logos\icon.ico
UninstallDisplayIcon={app}\Anything.exe
UninstallDisplayName=Anything
OutputDir={#OutputDir}
OutputBaseFilename=anything-v{#AppVersion}-windows-x64-setup
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
; Anything may be running in the notification area; close it before replacing the exe.
CloseApplications=force
RestartApplications=no

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#SourceExe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion
Source: "..\..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\CHANGELOG.md"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Anything"; Filename: "{app}\Anything.exe"
Name: "{autodesktop}\Anything"; Filename: "{app}\Anything.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\Anything.exe"; Description: "{cm:LaunchProgram,Anything}"; Flags: nowait postinstall skipifsilent
