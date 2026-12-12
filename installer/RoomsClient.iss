; Windows installer for RoomsClient, built by the release workflow: iscc /DAppVersion=0.3.1 installer\RoomsClient.iss
; Per-user install: no admin prompt, and the app can replace its own exe when it self-updates.

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif

[Setup]
AppId={{6E1B2B4C-1E5A-4C8F-9A7D-52C1D7A0B6F3}
AppName=RoomsClient
AppVersion={#AppVersion}
AppVerName=RoomsClient {#AppVersion}
AppPublisher=Rooms KG
AppPublisherURL=https://rooms.kg
DefaultDirName={localappdata}\Programs\RoomsClient
DisableDirPage=yes
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
OutputDir=..\dist
OutputBaseFilename=RoomsClient-Setup-v{#AppVersion}
SetupIconFile=..\assets\icon.ico
UninstallDisplayIcon={app}\RoomsClient.exe
UninstallDisplayName=RoomsClient
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
CloseApplications=no

[Languages]
Name: "ru"; MessagesFile: "compiler:Languages\Russian.isl"
Name: "en"; MessagesFile: "compiler:Default.isl"

[CustomMessages]
ru.Launch=Запустить RoomsClient
en.Launch=Launch RoomsClient
ru.WipeData=Удалить и данные программы?%n%nКомпьютер будет отвязан от отеля, а неотправленные сканы паспортов, журналы и настройки удалены. Если вы переустанавливаете программу, нажмите «Нет».
en.WipeData=Delete the program's data too?%n%nThis computer will be unpaired from the hotel; unsent passport scans, logs and settings will be deleted. If you are reinstalling, choose No.

[Files]
Source: "..\stage\RoomsClient.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{userprograms}\RoomsClient"; Filename: "{app}\RoomsClient.exe"

[Run]
Filename: "{app}\RoomsClient.exe"; Description: "{cm:Launch}"; Flags: nowait postinstall

[UninstallRun]
Filename: "{sys}\taskkill.exe"; Parameters: "/IM RoomsClient.exe /F"; Flags: runhidden; RunOnceId: "StopRoomsClient"

[UninstallDelete]
; Leftovers of self-updates. The data in %LOCALAPPDATA%\RoomsClient is asked about below.
Type: filesandordirs; Name: "{app}"

[Registry]
; The app registers itself to start at login; the uninstaller takes that away.
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: none; ValueName: "RoomsClient"; Flags: uninsdeletevalue dontcreatekey

[Code]
// A running copy holds the exe open: stop it before files are replaced.
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Code: Integer;
begin
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/IM RoomsClient.exe /F', '', SW_HIDE, ewWaitUntilTerminated, Code);
  Sleep(500);
  Result := '';
end;

// The data folder holds the hotel's token and passport scans not sent yet: kept only for a reinstall.
procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Code: Integer;
begin
  if CurUninstallStep <> usUninstall then
    Exit;
  if SuppressibleMsgBox(CustomMessage('WipeData'), mbConfirmation, MB_YESNO or MB_DEFBUTTON2, IDNO) <> IDYES then
    Exit;
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/IM RoomsClient.exe /F', '', SW_HIDE, ewWaitUntilTerminated, Code);
  Sleep(500);
  Exec(ExpandConstant('{app}\RoomsClient.exe'), 'wipe', '', SW_HIDE, ewWaitUntilTerminated, Code);
  DelTree(ExpandConstant('{localappdata}\RoomsClient'), True, True, True);
end;
