; 夜录 (Yelu) Windows IME Installer (Inno Setup 6+)
; Features:
; - Installs to C:\Program Files\Yelu with AppContainer/UWP read permissions
; - Registers dual x64 (+ optional x86 WoW64) TSF COM DLLs via ime-reg.exe
; - Zero-reboot activation into Windows Language Bar (Win + Space) via InstallLayoutOrTip
; - Graceful locked-DLL upgrade (stops daemon + rename-in-place / restartreplace)
; - Optional Plangothic Extended Unicode CJK Fallback Font install (renders 𰻞 U+30EDE everywhere)
; - Clean Installed Apps uninstallation with option to preserve %APPDATA%\Yelu learned data

#define MyAppName "Yelu"
#define MyAppDisplayName "夜录 (Yelu)"
#ifndef MyAppVersion
  #define MyAppVersion "0.7.0"
#endif
#define MyAppPublisher "Yelu"

[Setup]
AppId={{7A4C8E12-5B21-4D9A-9F3E-6C1D8E2B4A00}
AppName={#MyAppDisplayName}
AppVersion={#MyAppVersion}
AppPublisher={#MyAppPublisher}
DefaultDirName={autopf}\{#MyAppName}
UsePreviousAppDir=no
DefaultGroupName={#MyAppDisplayName}
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
PrivilegesRequired=admin
OutputDir=..\dist
#ifdef BuildPatch
OutputBaseFilename=Yelu-Patch-{#MyAppVersion}
#else
OutputBaseFilename=Yelu-Setup-{#MyAppVersion}
#endif
SetupIconFile=..\assets\icon.ico
UninstallDisplayIcon={app}\ime-daemon.exe
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
DisableProgramGroupPage=yes
CloseApplications=no
RestartApplications=no
UninstallDisplayName=夜录 (Yelu) 中文输入法

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "autostart"; Description: "Start 夜录 (Yelu) automatically when Windows starts"; Flags: checkedonce
#ifndef BuildPatch
Name: "install_plangothic"; Description: "Install Extended Unicode CJK fallback font (Plangothic) so rare characters like 𰻞 display across all Windows apps"; Flags: checkedonce
#endif

[Files]
; Core binaries & multi-size Windows icon
Source: "..\target\release\ime-daemon.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\target\release\ime-reg.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\target\release\ime_tsf.dll"; DestDir: "{app}"; DestName: "ime_tsf_x64.dll"; Flags: ignoreversion restartreplace uninsrestartdelete
Source: "..\assets\icon.ico"; DestDir: "{app}"; Flags: ignoreversion

; Optional 32-bit WoW64 TSF DLL (for legacy 32-bit apps) — included when built with i686-pc-windows-msvc
Source: "..\target\i686-pc-windows-msvc\release\ime_tsf.dll"; DestDir: "{app}"; DestName: "ime_tsf_x86.dll"; Flags: ignoreversion restartreplace uninsrestartdelete skipifsourcedoesntexist

#ifndef BuildPatch
; Compiled 155K-entry bilingual dictionary & 19.3M INT8 neural model
Source: "..\data\ime_full.imedict"; DestDir: "{app}\data"; Flags: ignoreversion
Source: "..\data\models\ime_8m_int8.imelm"; DestDir: "{app}\data\models"; Flags: ignoreversion skipifsourcedoesntexist

; Optional Plangothic Extended Unicode fallback fonts (SIL OFL 1.1)
; Always copied privately for the candidate popup, and optionally registered system-wide!
Source: "..\data\fonts\PlangothicP1-Regular.ttf"; DestDir: "{app}\fonts"; Flags: ignoreversion skipifsourcedoesntexist
Source: "..\data\fonts\PlangothicP2-Regular.ttf"; DestDir: "{app}\fonts"; Flags: ignoreversion skipifsourcedoesntexist
Source: "..\data\fonts\PlangothicP1-Regular.ttf"; DestDir: "{autofonts}"; FontInstall: "Plangothic P1"; Tasks: install_plangothic; Flags: onlyifdoesntexist uninsneveruninstall skipifsourcedoesntexist
Source: "..\data\fonts\PlangothicP2-Regular.ttf"; DestDir: "{autofonts}"; FontInstall: "Plangothic P2"; Tasks: install_plangothic; Flags: onlyifdoesntexist uninsneveruninstall skipifsourcedoesntexist
#endif

[Registry]
; Auto-start daemon on logon
Root: HKLM; Subkey: "SOFTWARE\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "YeluDaemon"; ValueData: """{app}\ime-daemon.exe"""; Tasks: autostart; Flags: uninsdeletevalue
; Remove legacy LingType autostart entry on upgrade so it doesn't launch twice
Root: HKLM; Subkey: "SOFTWARE\Microsoft\Windows\CurrentVersion\Run"; ValueName: "LingTypeDaemon"; Flags: deletevalue

[Icons]
Name: "{group}\Uninstall 夜录 (Yelu)"; Filename: "{uninstallexe}"; IconFilename: "{app}\icon.ico"

[Run]
; Ensure ALL APPLICATION PACKAGES (UWP / Windows Search / Store apps) have Read+Execute on install dir
Filename: "icacls.exe"; Parameters: """{app}"" /grant ""*S-1-15-2-1:(OI)(CI)RX"" /T /Q"; Flags: runhidden waituntilterminated
; Register 64-bit (+ 32-bit if present) TSF COM server in HKLM with our Crescent Keycap icon (replaces generic 简体 in taskbar & Win+Space!)
Filename: "{app}\ime-reg.exe"; Parameters: "install --dll64 ""{app}\ime_tsf_x64.dll"" --icon ""{app}\icon.ico"""; Check: not HasX86Dll; Flags: runhidden waituntilterminated
Filename: "{app}\ime-reg.exe"; Parameters: "install --dll64 ""{app}\ime_tsf_x64.dll"" --dll32 ""{app}\ime_tsf_x86.dll"" --icon ""{app}\icon.ico"""; Check: HasX86Dll; Flags: runhidden waituntilterminated
; Activate 夜录 (Yelu) and start daemon inside the ACTUAL logged-in desktop user's session
; (even when UAC elevated via a separate Admin account so the tray icon & %APPDATA%\Yelu belong to the desktop user!)
Filename: "{app}\ime-reg.exe"; Parameters: "launch-desktop --wait ""{app}\ime-reg.exe"" activate-user"; Flags: runhidden waituntilterminated
Filename: "{app}\ime-reg.exe"; Parameters: "launch-desktop ""{app}\ime-daemon.exe"""; Flags: runhidden waituntilterminated

[UninstallRun]
; Cleanly unregister TSF profile (removes from Win + Space) and stop daemon before deleting files
Filename: "taskkill.exe"; Parameters: "/F /IM ime-daemon.exe"; Flags: runhidden waituntilterminated; RunOnceId: "StopYeluDaemon"
Filename: "{app}\ime-reg.exe"; Parameters: "uninstall"; Flags: runhidden waituntilterminated; RunOnceId: "UnregisterYeluTSF"

[Code]
function HasX86Dll: Boolean;
begin
  Result := FileExists(ExpandConstant('{app}\ime_tsf_x86.dll'));
end;

procedure MoveLockedDllAside(const DllPath: String);
var
  BackupPath: String;
  OldFiles: TFindRec;
  Dir: String;
begin
  Dir := ExtractFilePath(DllPath);
  if FindFirst(DllPath + '.old.*', OldFiles) then
  begin
    try
      repeat
        DeleteFile(Dir + OldFiles.Name);
      until not FindNext(OldFiles);
    finally
      FindClose(OldFiles);
    end;
  end;

  if FileExists(DllPath) then
  begin
    if not DeleteFile(DllPath) then
    begin
      BackupPath := DllPath + '.old.' + GetDateTimeString('yyyymmddhhnnss', #0, #0);
      if RenameFile(DllPath, BackupPath) then
      begin
        try
          RestartReplace(BackupPath, '');
        except
        end;
      end;
    end;
  end;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  ResultCode: Integer;
begin
  // 1. Rename ime-daemon.exe aside FIRST (both new Yelu and legacy LingType dir) so running TSF DLLs cannot respawn it!
  MoveLockedDllAside(ExpandConstant('{app}\ime-daemon.exe'));
  MoveLockedDllAside(ExpandConstant('{autopf}\LingType\ime-daemon.exe'));
  // 2. Kill running daemon (and legacy settings app if upgrading from 0.4.x) cleanly
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM ime-daemon.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM ime-settings.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Sleep(250);
  // Clean up legacy WebView2 settings binary if present
  DeleteFile(ExpandConstant('{app}\ime-settings.exe'));
  // 3. Rename any locked TSF DLLs aside in-place — never touch the user's browser, terminal, or IDE!
  MoveLockedDllAside(ExpandConstant('{app}\ime_tsf_x64.dll'));
  MoveLockedDllAside(ExpandConstant('{app}\ime_tsf_x86.dll'));
  Result := '';
end;

function NeedRestart: Boolean;
begin
  Result := False;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  UserDataDir: String;
begin
  if CurUninstallStep = usPostUninstall then
  begin
    UserDataDir := ExpandConstant('{userappdata}\Yelu');
    if DirExists(UserDataDir) then
    begin
      if MsgBox('Do you also want to delete your personal learned dictionary and settings in ' + UserDataDir + '?', mbConfirmation, MB_YESNO or MB_DEFBUTTON2) = IDYES then
      begin
        DelTree(UserDataDir, True, True, True);
      end;
    end;
  end;
end;
