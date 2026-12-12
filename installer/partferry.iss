; Inno Setup script for Partferry.
; Built by .github/workflows/release.yml:
;   iscc /DAppVersion=1.2.3 /DSourceDir=..\dist\app installer\partferry.iss

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#ifndef SourceDir
  #define SourceDir "..\dist\app"
#endif

[Setup]
AppId={{B6C3E0D2-5A1F-4E7B-9C2D-50415254464E}
AppName=Partferry
AppVersion={#AppVersion}
AppVerName=Partferry {#AppVersion}
AppPublisher=ferrytools
AppPublisherURL=https://github.com/ferrytools/partferry
AppSupportURL=https://github.com/ferrytools/partferry/issues
AppUpdatesURL=https://github.com/ferrytools/partferry/releases
DefaultDirName={autopf}\Partferry
DisableProgramGroupPage=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.17763
PrivilegesRequired=admin
LicenseFile=..\LICENSE
OutputDir=..\dist
OutputBaseFilename=Partferry-{#AppVersion}-Setup-x64
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
UninstallDisplayIcon={app}\Partferry.exe
SetupIconFile=..\app\Partferry.App\Assets\partferry.ico
WizardSmallImageFile=wizard-small-55.bmp,wizard-small-110.bmp
UninstallDisplayName=Partferry
CloseApplications=yes

[Languages]
Name: "de"; MessagesFile: "compiler:Languages\German.isl"
Name: "en"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#SourceDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs; Excludes: "*.pdb"

[Icons]
Name: "{autoprograms}\Partferry"; Filename: "{app}\Partferry.exe"
Name: "{autodesktop}\Partferry"; Filename: "{app}\Partferry.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\Partferry.exe"; Description: "{cm:LaunchProgram,Partferry}"; Flags: nowait postinstall skipifsilent

[Code]
// An interrupted partition move must be finished with the installed version
// before Partferry is removed or replaced.
function MoveJournalExists(): Boolean;
begin
  Result := FileExists(ExpandConstant('{commonappdata}\Partferry\move-journal.json'));
end;

function InitializeSetup(): Boolean;
begin
  Result := True;
  if MoveJournalExists() then
  begin
    MsgBox('Eine Partitionsverschiebung wurde unterbrochen und ist noch nicht abgeschlossen.' + #13#10 +
           'Bitte zuerst Partferry starten und „Fortsetzen“ wählen.', mbError, MB_OK);
    Result := False;
  end;
end;

function InitializeUninstall(): Boolean;
begin
  Result := True;
  if MoveJournalExists() then
  begin
    MsgBox('Eine Partitionsverschiebung wurde unterbrochen und ist noch nicht abgeschlossen.' + #13#10 +
           'Partferry wird benötigt, um sie fortzusetzen, und wird deshalb nicht entfernt.', mbError, MB_OK);
    Result := False;
  end;
end;
