; Arke's installer (Inno Setup 6.7.4 or later; 6.6 brought dark mode).
;
;   iscc /DAppVersion=0.4.0 /DArch=x64 /DSourceExe=..\dist\arke-0.4.0.exe /O..\dist installer\arke.iss
;
; `cargo xtask build` runs this when Inno Setup is installed. It installs for the current user by
; default (%LOCALAPPDATA%\Programs\Arke, no administrator approval); the first dialog also offers
; "all users" (Program Files). Besides the files it only writes the uninstall entry Windows lists
; under Settings > Apps, and for all users Arke's COM class (see [Registry]).
;
; Arke's own updater runs a newer setup with /VERYSILENT /SUPPRESSMSGBOXES /NORESTART
; /NOREDIRECTIONGUARD, and /LAUNCH to start Arke again when it is done (with /BACKGROUND: in the
; background, no window). Without /LAUNCH (Arke was quit) nothing starts; the next start is the new
; version.
;
; RedirectionGuard (#406): Inno Setup 6.7.0 and later turn on this Windows mitigation for Setup,
; and a process with it can't follow junctions a standard user made (Scoop's `current`: os error
; 448). 6.7.0 to 6.7.3 pass it on to the Arke started by [Run], and so does 6.7.4 when Setup didn't
; have to ask for elevation, as in a per-user install; Arke then starts itself again through the
; desktop shell (crates/app/src/platform/windows/redirection_guard.rs). An update is per-user and
; silent, so the updater turns the mitigation off for it (/NOREDIRECTIONGUARD); an install started
; by hand keeps it.
; Uninstalling runs `资源管理.exe --uninstall --quiet` first, which undoes what Arke changed itself
; (the search service, "Open folders in Arke", saved passwords, its data folders). Settings are
; kept or removed as asked; /KEEPSETTINGS or /REMOVESETTINGS answer for the in-app "Remove Arke".
;
; The program file goes in as 资源管理.exe.new, is started once to see that it runs, and takes the name
; 资源管理.exe by two renames, the old one becoming 资源管理.exe.kept (`PutNewIn`). Left to Inno Setup, the
; old file is deleted before the new one takes its name, and rolling back doesn't bring it back, so
; a rename that failed left no Arke at all (#1723); and whatever runs from 资源管理.exe had to be ended
; first, with the windows of the programs in Arke's menu helper (#1739). A running program can be
; renamed, and goes on with the file it started from.
; When an update fails, the old version is there or goes back, and is started again. If no 资源管理.exe
; can be had at all, folders are handed back to File Explorer. Setup's log is kept as
; setup-failed.log beside Arke's own log, and the download's signature is renamed to .failed: no
; Arke runs a download without its signature, and one that knows the mark doesn't put that version
; in by itself again (crates/app/src/update.rs, `failed_setups`).

; 6.7.0 to 6.7.3 pass RedirectionGuard on to the programs [Run] starts (see above).
#if Ver < EncodeVer(6,7,4)
  #error Inno Setup 6.7.4 or later is needed (6.7.0 to 6.7.3 pass RedirectionGuard on to Arke, #406)
#endif

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#ifndef Arch
  #define Arch "x64"
#endif
; Previews only: /DWizardMode=light or dark; releases follow Windows (dynamic).
#ifndef WizardMode
  #define WizardMode "dynamic"
#endif
#ifndef SourceExe
  #error Pass /DSourceExe=<path to 资源管理.exe>
#endif
#if Arch == "arm64"
  #define ArchSuffix "-arm64"
  #define ArchAllowed "arm64"
#else
  #define ArchSuffix ""
  #define ArchAllowed "x64compatible"
#endif

[Setup]
AppId={{3593FF9D-559F-4CAF-98F5-21A310C846D4}
AppName=资源管理
AppVersion={#AppVersion}
AppVerName=资源管理 {#AppVersion}
AppPublisher=Arke contributors
AppPublisherURL=https://github.com/chshch1/PC-Exp
AppSupportURL=https://github.com/chshch1/PC-Exp/issues
AppUpdatesURL=https://github.com/chshch1/PC-Exp/releases
VersionInfoVersion={#Copy(AppVersion, 1, Pos("-", AppVersion + "-") - 1)}
VersionInfoProductName=资源管理
VersionInfoDescription=资源管理 安装程序
DefaultDirName={autopf}\资源管理
DisableProgramGroupPage=yes
DisableReadyPage=yes
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
ArchitecturesAllowed={#ArchAllowed}
ArchitecturesInstallIn64BitMode={#ArchAllowed}
MinVersion=10.0.17763
; ASCII, as GitHub drops every non-ASCII character from an asset name: the download is
; `ziyuanguanli-<version>-setup.exe`, the program it installs `资源管理.exe`.
OutputBaseFilename=ziyuanguanli-{#AppVersion}{#ArchSuffix}-setup
SetupIconFile=..\crates\app\assets\brand\arke.ico
UninstallDisplayIcon={app}\资源管理.exe
UninstallDisplayName=资源管理
WizardStyle=modern {#WizardMode}
WizardSizePercent=100
WizardImageFile=wizard-100.bmp,wizard-125.bmp,wizard-150.bmp,wizard-175.bmp,wizard-200.bmp
WizardSmallImageFile=wizard-small-100.bmp,wizard-small-125.bmp,wizard-small-150.bmp,wizard-small-175.bmp,wizard-small-200.bmp
; Dynamic mode takes separate images for dark; the transparent ones work on both backgrounds.
WizardImageFileDynamicDark=wizard-100.bmp,wizard-125.bmp,wizard-150.bmp,wizard-175.bmp,wizard-200.bmp
WizardSmallImageFileDynamicDark=wizard-small-100.bmp,wizard-small-125.bmp,wizard-small-150.bmp,wizard-small-175.bmp,wizard-small-200.bmp
WizardImageAlphaFormat=defined
WizardImageStretch=no
WizardImageBackColor=$fbfbfb
WizardImageBackColorDynamicDark=$272727
Compression=lzma2/max
SolidCompression=yes
; Arke is asked to quit first (PrepareToInstall). Nothing else is closed: see above.
CloseApplications=no
RestartApplications=no
; A log in the temp folder every time: an update runs unseen, and its log says why it failed.
SetupLogging=yes

; Every language of the app that this Inno Setup has a translation for. Some ship as unofficial
; translations, and which ones differ between versions, so each is added only when its file is
; there. The names are the language codes of the app, lower case without the dash (`ptbr`).
#define ZhCn FileExists(CompilerPath + "Languages\ChineseSimplified.isl")

[Languages]
Name: "en"; MessagesFile: "compiler:Default.isl"
#if ZhCn
Name: "zhcn"; MessagesFile: "compiler:Languages\ChineseSimplified.isl"
#endif

[Messages]
; The tasks page starts the install (no Ready page), and its button says so.
en.SelectTasksLabel2=Select the additional tasks you would like Setup to perform while installing [name], then click Install.
#if Arch == "arm64"
; What Setup says on a PC `ArchitecturesAllowed` leaves out (a Windows too old has a message of its
; own). Its usual text blames the version of Windows (#1507).
en.WindowsVersionNotSupported=This is the ARM64 version of 资源管理, for Windows PCs with an ARM processor. This PC needs the other one: ziyuanguanli-setup.exe, on the same download page.
#if ZhCn
zhcn.WindowsVersionNotSupported=这是资源管理的 ARM64 版，给使用 ARM 处理器的 Windows 电脑。这台电脑要用另一个安装包：同一个下载页的 ziyuanguanli-setup.exe。
#endif
#endif

[CustomMessages]
en.KeepSettings=Keep your Arke settings, pinned folders and workspaces for next time?
#if ZhCn
zhcn.KeepSettings=要保留资源管理的设置、固定的文件夹和工作区，下次安装时继续使用吗？
#endif

[Tasks]
; Shortcuts are made on a first install only (`Updating`, #1712): Setup would otherwise tick this
; again as the last install left it and bring back a shortcut the user deleted or moved.
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#SourceExe}"; DestDir: "{app}"; DestName: "资源管理.exe.new"; Flags: ignoreversion; AfterInstall: PutNewIn

[InstallDelete]
; The name the program had before 0.1.0: an upgrade from it would otherwise leave its exe beside
; 资源管理.exe, and its Start menu and desktop shortcuts pointing at that exe once it is gone.
; Inno keeps the previous folder (`UsePreviousAppDir`), so these go from there.
Type: files; Name: "{app}\arke.exe"
Type: files; Name: "{app}\arke.exe.new"
Type: files; Name: "{app}\arke.exe.kept*"
Type: files; Name: "{autoprograms}\Arke.lnk"
Type: files; Name: "{autodesktop}\Arke.lnk"

[UninstallDelete]
; Setup only knows 资源管理.exe.new.
Type: files; Name: "{app}\资源管理.exe"
Type: files; Name: "{app}\资源管理.exe.kept*"

[Icons]
; The installed copy's AppUserModelID (`crates/platform/src/windows/app_id.rs`): pinned from
; these, Arke shares the taskbar button of its windows (#589).
; An update makes none (`Updating`): one the user deleted stays deleted, one they moved stays where
; it is, and one that is there isn't touched (it points at the same 资源管理.exe).
Name: "{autoprograms}\资源管理"; Filename: "{app}\资源管理.exe"; AppUserModelID: "Koimsurai.Arke"; Check: IsFirstInstall
Name: "{autodesktop}\资源管理"; Filename: "{app}\资源管理.exe"; AppUserModelID: "Koimsurai.Arke"; Tasks: desktopicon; Check: IsFirstInstall

[Registry]
; All users only (#451): "Open folders in Arke" points folders at Arke's COM class from HKCU, but a
; program running as administrator doesn't read per-user COM classes, so it got "Class not
; registered". The class in HKLM lets it reach Arke; RunAs "Interactive User" makes COM start
; 资源管理.exe as the signed-in user, never as administrator. On its own (the setting off) nothing uses
; it. Uninstalling deletes both keys.
Root: HKLM; Subkey: "Software\Classes\CLSID\{{8F3B6C21-4E7A-4D2B-9C5E-A1D04F7E3340}"; ValueType: string; ValueName: ""; ValueData: "资源管理"; Flags: uninsdeletekey; Check: IsAdminInstallMode
Root: HKLM; Subkey: "Software\Classes\CLSID\{{8F3B6C21-4E7A-4D2B-9C5E-A1D04F7E3340}"; ValueType: string; ValueName: "AppID"; ValueData: "{{8F3B6C21-4E7A-4D2B-9C5E-A1D04F7E3340}"; Check: IsAdminInstallMode
Root: HKLM; Subkey: "Software\Classes\CLSID\{{8F3B6C21-4E7A-4D2B-9C5E-A1D04F7E3340}\LocalServer32"; ValueType: string; ValueName: ""; ValueData: """{app}\资源管理.exe"""; Check: IsAdminInstallMode
Root: HKLM; Subkey: "Software\Classes\AppID\{{8F3B6C21-4E7A-4D2B-9C5E-A1D04F7E3340}"; ValueType: string; ValueName: "RunAs"; ValueData: "Interactive User"; Flags: uninsdeletekey; Check: IsAdminInstallMode

[Run]
; Each Arke started here says so (`--from-setup`, and 0 in `--after-update 0`): it starts itself
; again through the desktop shell, or the programs it opens stay tied to Setup (#414).
Filename: "{app}\资源管理.exe"; Parameters: "--from-setup"; Description: "{cm:LaunchProgram,资源管理}"; Flags: nowait postinstall skipifsilent runasoriginaluser
; After an update Arke reopens the tabs that were open (`--after-update`; 0: the old process is
; already gone, there is nothing to wait for).
Filename: "{app}\资源管理.exe"; Parameters: "--after-update 0"; Check: LaunchAfterUpdate; Flags: nowait runasoriginaluser
; Updated while Arke ran in the background with no window open: back in the background.
Filename: "{app}\资源管理.exe"; Parameters: "--from-setup --background"; Check: LaunchInBackground; Flags: nowait runasoriginaluser

[Code]
const
  UninstallKey = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\{3593FF9D-559F-4CAF-98F5-21A310C846D4}_is1';
  { Setup's exit code when the old version is back although the files went in. }
  ExitPutBack = 100;

var
  KeepSettings: Boolean;
  { The program file, the name the old one gets, and the version Windows lists for it. }
  Exe, Kept, KeptVersion: String;
  { The new program file is in place and starts. }
  Installed: Boolean;
  { [Run] starts whatever 资源管理.exe is there, the old one too. }
  StartedByRun: Boolean;
  { An Arke of this install mode is there already (set before anything is installed: Setup writes
    its own entry at the end). }
  Updating: Boolean;

function HasParam(Name: String): Boolean;
begin
  Result := Pos(Uppercase(Name), Uppercase(GetCmdTail)) > 0;
end;

{ For [Icons]: a Check names a function. }
function IsFirstInstall: Boolean;
begin
  Result := not Updating;
end;

{ An update has nothing to ask on the tasks page: its only task is a shortcut, and an update makes
  none. The page would offer the box ticked as the last install left it (#1712). }
function ShouldSkipPage(PageID: Integer): Boolean;
begin
  Result := (PageID = wpSelectTasks) and RegKeyExists(HKA, UninstallKey);
end;

{ Arke's updater passes /LAUNCH so the new version starts when the silent update is done. }
function LaunchAfterUpdate: Boolean;
begin
  Result := WizardSilent and HasParam('/LAUNCH') and not HasParam('/BACKGROUND');
end;

{ /LAUNCH /BACKGROUND: Arke ran in the background with no window, and goes back to that. }
function LaunchInBackground: Boolean;
begin
  Result := WizardSilent and HasParam('/LAUNCH') and HasParam('/BACKGROUND');
end;

{ Without the Ready page, the page before it starts the install: say so on its button. }
procedure CurPageChanged(CurPageID: Integer);
begin
  if CurPageID = wpSelectTasks then
    WizardForm.NextButton.Caption := SetupMessage(msgButtonInstall);
end;

{ Renames a file, trying for up to 10 s: security software may have it open for a moment. }
function RenamePatiently(From, Target: String): Boolean;
var
  I: Integer;
begin
  for I := 1 to 20 do
  begin
    Result := RenameFile(From, Target);
    if Result then
      Break;
    Sleep(500);
  end;
  Log(Format('%s to %s: %d', [ExtractFileName(From), ExtractFileName(Target), Ord(Result)]));
end;

{ Frees the name 资源管理.exe.kept. What an update before left there is deleted, or moved aside while
  something still runs from it; the next Arke that starts deletes those too
  (crates/app/src/update.rs, `clean_up_old`). }
procedure FreeKept;
var
  I: Integer;
begin
  for I := 1 to 99 do
    DeleteFile(Kept + IntToStr(I));
  if not FileExists(Kept) or DeleteFile(Kept) then
    Exit;
  for I := 1 to 99 do
    if not FileExists(Kept + IntToStr(I)) and RenameFile(Kept, Kept + IntToStr(I)) then
      Break;
end;

{ Puts the old program file back when there is none. Returns whether there is one now. }
function PutOldBack: Boolean;
begin
  Result := FileExists(Exe) or (FileExists(Kept) and RenamePatiently(Kept, Exe));
end;

{ Deletes `Key`\command when it starts this program file, and the keys above it once they are
  empty (an empty one hides Windows' own), up to but not including `Top`. }
procedure HandBack(Key, Top: String);
var
  Command: String;
begin
  if not RegQueryStringValue(HKCU, Key + '\command', '', Command) then
    Exit;
  if Pos(Lowercase('"' + Exe + '"'), Lowercase(Command)) <> 1 then
    Exit;
  RegDeleteKeyIncludingSubkeys(HKCU, Key + '\command');
  while (CompareText(Key, Top) <> 0) and RegDeleteKeyIfEmpty(HKCU, Key) do
    Key := ExtractFileDir(Key);
  Log('Handed back to File Explorer: ' + Key);
end;

{ No Arke is left to open folders with: File Explorer opens them again, and Win+E. What
  `arke --restore-explorer` does, for when there is no program to run
  (crates/core/src/folder_handler.rs). The setting and Arke's own record of what was there before
  stay, so an Arke installed later takes folders over again. }
procedure HandFoldersBack;
begin
  HandBack('Software\Classes\Folder\shell\open', 'Software\Classes\Folder');
  HandBack('Software\Classes\Folder\shell\explore', 'Software\Classes\Folder');
  HandBack('Software\Classes\CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}\shell\opennewwindow',
    'Software\Classes\CLSID');
end;

{ Ask a running Arke to quit. Nothing happens when none is running. }
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Code: Integer;
begin
  Result := '';
  Exe := ExpandConstant('{app}\资源管理.exe');
  Kept := Exe + '.kept';
  Updating := RegKeyExists(HKA, UninstallKey);
  if not RegQueryStringValue(HKA, UninstallKey, 'DisplayVersion', KeptVersion) then
    KeptVersion := '';
  if FileExists(Exe) then
  begin
    { Returns once Arke is gone (up to 10 s). What still runs keeps the old file. }
    Exec(Exe, '--quit', '', SW_HIDE, ewWaitUntilTerminated, Code);
  end;
end;

{ The new program file is there as 资源管理.exe.new (before [Run]): it takes the place of the old one if
  it starts, which security software may prevent. On a first install there is nothing to lose. }
procedure PutNewIn;
var
  New: String;
  Code: Integer;
begin
  StartedByRun := True;
  New := Exe + '.new';
  if Exec(New, '--version', '', SW_HIDE, ewWaitUntilTerminated, Code) and (Code = 0)
    or not FileExists(Exe) and not FileExists(Kept) then
  begin
    if not FileExists(Exe) then
      Installed := RenamePatiently(New, Exe)
    else
    begin
      FreeKept;
      Installed := RenamePatiently(Exe, Kept) and RenamePatiently(New, Exe);
    end;
  end
  else
    Log(Format('The new version does not start: %d', [Code]));
  if Installed then
    Exit;
  PutOldBack;
  DeleteFile(New);
  { By hand: the last page says Arke was installed. }
  if not WizardSilent then
    MsgBox(SetupMessage(msgSetupAborted), mbError, MB_OK);
end;

{ What is done after a failure, with the old version back or not. }
procedure AfterFailure(Back: Boolean);
var
  Code: Integer;
  Source, Arguments: String;
begin
  { Arke would find the download again and put it in by itself, over and over. The file itself is
    in use while Setup runs. }
  Source := ExpandConstant('{srcexe}');
  if Pos('\arke\updates\', Lowercase(Source)) > 0 then
  begin
    DeleteFile(Source + '.failed');
    RenameFile(Source + '.minisig', Source + '.failed');
  end;
  { Windows' list of apps got the new version's number when the files went in. }
  if Back and (KeptVersion <> '') then
    RegWriteStringValue(HKA, UninstallKey, 'DisplayVersion', KeptVersion);
  if not Back then
    HandFoldersBack
  else if not StartedByRun and WizardSilent and HasParam('/LAUNCH') then
  begin
    Arguments := '--after-update 0';
    if HasParam('/BACKGROUND') then
      Arguments := '--from-setup --background';
    ExecAsOriginalUser(Exe, Arguments, '', SW_SHOWNORMAL, ewNoWait, Code);
  end;
  Log(Format('Arke was not installed. The version from before is there: %d', [Ord(Back)]));
  if DirExists(ExpandConstant('{localappdata}\Arke')) then
    FileCopy(ExpandConstant('{log}'), ExpandConstant('{localappdata}\Arke\setup-failed.log'), False);
end;

{ The last thing Setup does, after a failure and a cancel too. }
procedure DeinitializeSetup;
var
  Back: Boolean;
begin
  if Exe = '' then
    Exit;
  { Looked at again: the new one may be gone by now, before or after [Run] tried to start it. }
  if not FileExists(Exe) then
  begin
    Installed := False;
    StartedByRun := False;
  end;
  Back := PutOldBack;
  { Stays while something still runs from it. }
  if Installed and Back then
    DeleteFile(Kept);
  if not Installed or not Back then
    AfterFailure(Back);
end;

function GetCustomSetupExitCode: Integer;
begin
  Result := 0;
  if not Installed or not FileExists(Exe) then
    Result := ExitPutBack;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Params: String;
  Code, I: Integer;
begin
  if CurUninstallStep = usUninstall then
  begin
    if HasParam('/KEEPSETTINGS') then
      KeepSettings := True
    else if HasParam('/REMOVESETTINGS') then
      KeepSettings := False
    else if UninstallSilent then
      KeepSettings := True
    else
      KeepSettings := MsgBox(CustomMessage('KeepSettings'), mbConfirmation, MB_YESNO) = IDYES;
    Params := '--uninstall --quiet';
    if KeepSettings then
      Params := Params + ' --keep-settings';
    Exec(ExpandConstant('{app}\资源管理.exe'), Params, '', SW_HIDE, ewWaitUntilTerminated, Code);
    { Arke has quit, but Windows may hold its exe a moment longer: wait until it can go. }
    for I := 1 to 30 do
    begin
      if not FileExists(ExpandConstant('{app}\资源管理.exe')) then
        Break;
      if DeleteFile(ExpandConstant('{app}\资源管理.exe')) then
        Break;
      Sleep(500);
    end;
  end;
  { There was no 资源管理.exe to undo it (#1723): folders would stay with a program that is gone. }
  if CurUninstallStep = usPostUninstall then
  begin
    Exe := ExpandConstant('{app}\资源管理.exe');
    if not FileExists(Exe) then
      HandFoldersBack;
  end;
end;
