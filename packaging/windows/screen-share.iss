; Inno Setup 6 script for Screen Share (Windows x64)
; Supports per-user installation (%LOCALAPPDATA%, no UAC) or all-users installation (Program Files, UAC).

#ifndef AppVersion
  #define AppVersion "1.1.0"
#endif
#ifndef OutputBaseFilename
  #define OutputBaseFilename "screen-share-setup-dev-windows-x64"
#endif

[Setup]
AppId={{7B4E2A91-5F3C-4C8D-9E12-8A4B6C7D8E9F}}
AppName=Screen Share
AppVersion={#AppVersion}
AppPublisher=Screen Share
DefaultDirName={autopf}\Screen Share
DefaultGroupName=Screen Share
DisableProgramGroupPage=yes
LicenseFile=..\..\LICENSE
OutputDir=..\..\dist
OutputBaseFilename={#OutputBaseFilename}
SetupIconFile=..\..\crates\desktop-client\icons\icon.ico
UninstallDisplayIcon={app}\screen-share.exe
UninstallDisplayName=Screen Share
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=commandline dialog
CloseApplications=yes
RestartApplications=no
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"
Name: "brazilianportuguese"; MessagesFile: "compiler:Languages\BrazilianPortuguese.isl"
Name: "spanish"; MessagesFile: "compiler:Languages\Spanish.isl"

[CustomMessages]
english.RemoveConfigPrompt=Do you also want to remove saved Screen Share settings and trusted server fingerprints?
brazilianportuguese.RemoveConfigPrompt=Deseja também remover as configurações salvas do Screen Share e os códigos de servidores confiáveis?
spanish.RemoveConfigPrompt=¿Desea eliminar también la configuración guardada de Screen Share y las huellas de servidores de confianza?

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "..\..\target\release\screen-share.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Screen Share"; Filename: "{app}\screen-share.exe"
Name: "{autodesktop}\Screen Share"; Filename: "{app}\screen-share.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\screen-share.exe"; Description: "{cm:LaunchProgram,Screen Share}"; Flags: nowait postinstall skipifsilent
Filename: "{app}\screen-share.exe"; Flags: nowait skipifnotsilent runasoriginaluser; Check: ShouldAutoRelaunch

[Code]
function ShouldAutoRelaunch: Boolean;
begin
  Result := ExpandConstant('{param:AutoRelaunch|0}') = '1';
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  ConfigDir: String;
begin
  if (CurUninstallStep = usPostUninstall) and (not UninstallSilent) then
  begin
    ConfigDir := ExpandConstant('{userappdata}\ScreenShare');
    if DirExists(ConfigDir) then
    begin
      if MsgBox(CustomMessage('RemoveConfigPrompt'), mbConfirmation, MB_YESNO or MB_DEFBUTTON2) = IDYES then
      begin
        DelTree(ConfigDir, True, True, True);
      end;
    end;
  end;
end;
