; Installs for the current user only, so no administrator rights are needed.
; Built by build.ps1, which passes Version, Binaries and Output.

[Setup]
AppId={{7E0B2C5D-3C0B-4E1B-9C0E-6B7F5B1D9A42}
AppName=WhatsApp MCP
AppVersion={#Version}
AppPublisher=whatsapp-mcp-rust
AppPublisherURL=https://github.com/brammittendorff/whatsapp-mcp-rust
DefaultDirName={localappdata}\Programs\whatsapp-mcp
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
DisableDirPage=yes
DisableProgramGroupPage=yes
DisableReadyPage=yes
CloseApplications=no
ChangesEnvironment=yes
UninstallDisplayName=WhatsApp MCP
OutputDir={#Output}
OutputBaseFilename=whatsapp-mcp-setup
WizardStyle=modern
Compression=lzma2
SolidCompression=yes

[Files]
Source: "{#Binaries}\whatsapp-mcp.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Binaries}\whatsapp-mcp-background.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion

[Registry]
; Starts the service at every login.
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "whatsapp-mcp"; ValueData: """{app}\whatsapp-mcp-background.exe"""; Flags: uninsdeletevalue

[Icons]
Name: "{autoprograms}\Set up WhatsApp MCP"; Filename: "{cmd}"; Parameters: "/c ""mode con cols=100 lines=45 >nul & ""{app}\whatsapp-mcp.exe"" setup --yes & pause"""; WorkingDir: "{%USERPROFILE}"

[Run]
Filename: "{app}\whatsapp-mcp-background.exe"; Flags: nowait
Filename: "{cmd}"; Parameters: "/c ""mode con cols=100 lines=45 >nul & ""{app}\whatsapp-mcp.exe"" setup --yes & pause"""; WorkingDir: "{%USERPROFILE}"; Description: "Link my phone and connect my AI clients"; Flags: postinstall skipifsilent nowait

[UninstallRun]
Filename: "{app}\whatsapp-mcp.exe"; Parameters: "stop"; Flags: runhidden; RunOnceId: "stop"

[UninstallDelete]
Type: files; Name: "{app}\*.old"

[Code]
const
  EnvironmentKey = 'Environment';

function WithoutUs(Path: String): String;
begin
  Result := ';' + Path + ';';
  StringChangeEx(Result, ';' + ExpandConstant('{app}') + ';', ';', True);
  while (Length(Result) > 0) and (Result[1] = ';') do
    Delete(Result, 1, 1);
  while (Length(Result) > 0) and (Result[Length(Result)] = ';') do
    Delete(Result, Length(Result), 1);
end;

procedure ChangePath(Add: Boolean);
var
  Old, New: String;
begin
  if not RegQueryStringValue(HKCU, EnvironmentKey, 'Path', Old) then
    Old := '';
  New := WithoutUs(Old);
  if Add then
  begin
    if New <> '' then
      New := New + ';';
    New := New + ExpandConstant('{app}');
  end;
  if New <> Old then
    RegWriteExpandStringValue(HKCU, EnvironmentKey, 'Path', New);
end;

{ A program that is still in use cannot be replaced, but it can be renamed. }
procedure MoveAside(Name: String);
var
  Path: String;
begin
  Path := ExpandConstant('{app}\') + Name;
  DeleteFile(Path + '.old');
  if FileExists(Path) and not DeleteFile(Path) then
    RenameFile(Path, Path + '.old');
end;

{ Deployment tools can run this as Windows itself, where no user can find it. }
function InitializeSetup(): Boolean;
begin
  Result := Pos('\systemprofile\', Lowercase(ExpandConstant('{localappdata}') + '\')) = 0;
  if not Result then
  begin
    Log('This was started as SYSTEM. Install it as the user instead.');
    SuppressibleMsgBox('Install WhatsApp MCP as the user who will use it, not as SYSTEM.', mbCriticalError, MB_OK, IDOK);
  end;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Code: Integer;
begin
  Result := '';
  if FileExists(ExpandConstant('{app}\whatsapp-mcp.exe')) then
  begin
    if not Exec(ExpandConstant('{app}\whatsapp-mcp.exe'), 'stop', '', SW_HIDE, ewWaitUntilTerminated, Code) or (Code <> 0) then
    begin
      Result := 'The running service could not be stopped. End whatsapp-mcp.exe in Task Manager and try again.';
      exit;
    end;
    MoveAside('whatsapp-mcp.exe');
    MoveAside('whatsapp-mcp-background.exe');
  end;
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssPostInstall then
    ChangePath(True);
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Data: String;
begin
  if CurUninstallStep <> usPostUninstall then
    exit;
  ChangePath(False);
  Data := ExpandConstant('{localappdata}\whatsapp-mcp');
  if DirExists(Data) and not UninstallSilent then
    if MsgBox('Also delete your stored messages, settings and WhatsApp link?' + #13#10 + #13#10 + Data, mbConfirmation, MB_YESNO or MB_DEFBUTTON2) = IDYES then
      DelTree(Data, True, True, True);
end;
