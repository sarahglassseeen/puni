; PUNI setup (Inno Setup 6). Build with installer\build.ps1, which passes the
; version from Cargo.toml. Installs for the current user only (no admin), into
; %LOCALAPPDATA%\Programs\PUNI, with the same Start menu shortcut that PUNI
; makes itself (PUNI.lnk), so there is never a second one.
; CTY GILOTEX VN - https://gilotex.pro.vn/

#ifndef AppVersion
  #define AppVersion "0.7.0"
#endif
#ifndef PuniExe
  #define PuniExe "..\target\release\PUNI.exe"
#endif

[Setup]
AppId={{D50DBD63-3CDD-406D-BBE2-7F2923D286A7}
AppName=PUNI
AppVersion={#AppVersion}
AppVerName=PUNI {#AppVersion}
AppPublisher=CTY GILOTEX VN
AppPublisherURL=https://gilotex.pro.vn/
AppSupportURL=https://github.com/sarahglassseeen/puni
AppUpdatesURL=https://github.com/sarahglassseeen/puni/releases
AppCopyright=© 2026 CTY GILOTEX VN
VersionInfoVersion={#AppVersion}
VersionInfoCompany=CTY GILOTEX VN
VersionInfoDescription=PUNI Setup
VersionInfoProductName=PUNI
VersionInfoProductVersion={#AppVersion}
PrivilegesRequired=lowest
DefaultDirName={autopf}\PUNI
DisableProgramGroupPage=yes
DisableWelcomePage=no
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
OutputDir=..\target\installer
OutputBaseFilename=PUNI-Setup-{#AppVersion}
SetupIconFile=..\assets\icon.ico
UninstallDisplayIcon={app}\PUNI.exe
UninstallDisplayName=PUNI
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
ShowLanguageDialog=yes
LanguageDetectionMethod=none
; PUNI is closed by the code below, only the copy in the install folder.
CloseApplications=no

[Languages]
Name: "vi"; MessagesFile: "compiler:Default.isl,Vietnamese.isl"
Name: "en"; MessagesFile: "compiler:Default.isl"

[CustomMessages]
vi.PuniRunning=PUNI đang chạy. Trình cài đặt sẽ đóng PUNI để tiếp tục.
en.PuniRunning=PUNI is running. Setup will close it to continue.
vi.PuniStillRunning=PUNI vẫn đang chạy. Hãy thoát PUNI (chuột phải biểu tượng ở khay hệ thống, chọn Thoát) rồi thử lại.
en.PuniStillRunning=PUNI is still running. Quit it (right-click its tray icon, Quit) and try again.
vi.DeleteData=Xoá luôn dữ liệu của PUNI (cấu hình, API key, lịch sử chat, bộ nhớ) trong thư mục:%n%n%1%n%nChọn Không để giữ lại; cài lại sau vẫn dùng tiếp được.
en.DeleteData=Also delete PUNI's data (settings, API keys, chat history, memory) in:%n%n%1%n%nChoose No to keep it for a later install.

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#PuniExe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\PUNI"; Filename: "{app}\PUNI.exe"; WorkingDir: "{app}"; Comment: "PUNI"
Name: "{autodesktop}\PUNI"; Filename: "{app}\PUNI.exe"; WorkingDir: "{app}"; Tasks: desktopicon

[Run]
Filename: "{app}\PUNI.exe"; Description: "{cm:LaunchProgram,PUNI}"; Flags: nowait postinstall skipifsilent

[UninstallDelete]
; The note PUNI keeps next to its own shortcut.
Type: files; Name: "{autoprograms}\PUNI.lnk.target"

[Code]
const
  RunKey = 'Software\Microsoft\Windows\CurrentVersion\Run';

{ PowerShell over the PUNI processes started from Dir (the island and the
  desktop pet are PUNI.exe too). Returns the exit code. }
function PuniCommand(const Dir, Action: String): Integer;
var
  Code: Integer;
  D, Ps: String;
begin
  { A user name may hold an apostrophe (O'Brien), and so its folder. }
  D := Dir;
  StringChangeEx(D, '''', '''''', True);
  Ps := '$p = Get-Process PUNI -ErrorAction SilentlyContinue | Where-Object { $_.Path -and $_.Path.StartsWith(''' + D + '\'', [StringComparison]::OrdinalIgnoreCase) }; ' + Action;
  if not Exec(ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe'), '-NoProfile -NonInteractive -ExecutionPolicy Bypass -Command "' + Ps + '"', '', SW_HIDE, ewWaitUntilTerminated, Code) then
    Code := 0;
  Result := Code;
end;

function PuniRunning(const Dir: String): Boolean;
begin
  { Not 1: that is also what PowerShell says when it could not run the line. }
  Result := PuniCommand(Dir, 'if ($p) { exit 3 } else { exit 0 }') = 3;
end;

procedure StopPuni(const Dir: String);
begin
  PuniCommand(Dir, 'if ($p) { $p | Stop-Process -Force; Start-Sleep -Milliseconds 800 }; exit 0');
end;

{ Before files are copied: an older copy in the install folder must not be running. }
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Dir: String;
begin
  Result := '';
  Dir := ExpandConstant('{app}');
  if PuniRunning(Dir) then
  begin
    if SuppressibleMsgBox(CustomMessage('PuniRunning'), mbInformation, MB_OKCANCEL, IDOK) = IDOK then
      StopPuni(Dir);
    if PuniRunning(Dir) then
      Result := CustomMessage('PuniStillRunning');
  end;
end;

function InitializeUninstall(): Boolean;
var
  Dir: String;
begin
  Result := True;
  Dir := ExpandConstant('{app}');
  if PuniRunning(Dir) then
  begin
    if SuppressibleMsgBox(CustomMessage('PuniRunning'), mbInformation, MB_OKCANCEL, IDOK) <> IDOK then
    begin
      Result := False;
      Exit;
    end;
    StopPuni(Dir);
    if PuniRunning(Dir) then
    begin
      SuppressibleMsgBox(CustomMessage('PuniStillRunning'), mbError, MB_OK, IDOK);
      Result := False;
    end;
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Value, Data: String;
begin
  if CurUninstallStep <> usPostUninstall then
    Exit;
  { Starting with Windows: PUNI's own value, only when it points here. }
  if RegQueryStringValue(HKCU, RunKey, 'punibot', Value) and (Pos(Lowercase(ExpandConstant('{app}\PUNI.exe')), Lowercase(Value)) > 0) then
    RegDeleteValue(HKCU, RunKey, 'punibot');
  { The data stays unless the user says so (never asked in a silent uninstall). }
  Data := ExpandConstant('{%USERPROFILE}\.punibot');
  if (not UninstallSilent) and DirExists(Data) then
    if MsgBox(FmtMessage(CustomMessage('DeleteData'), [Data]), mbConfirmation, MB_YESNO or MB_DEFBUTTON2) = IDYES then
      DelTree(Data, True, True, True);
end;
