; ============================================================================
;  VoxFlow — per-user Windows installer
;  Inno Setup 6.7 script. IMPORTANT: build the packaged Tauri exe first.
;    cd voxflow
;    npm run tauri -- build --no-bundle
;  Then run installer\build-motion.cmd and compile with:
;    "C:\Program Files (x86)\Inno Setup 6\ISCC.exe" installer\VoxFlow.iss
;  Output: installer\Output\VoxFlow-Setup-3.0.0.exe
;
;  Do NOT compile this installer after a plain `cargo build --release`: that
;  Tauri binary stays in dev mode and opens http://localhost:1420 in WebView2.
; ----------------------------------------------------------------------------
;  PER-USER install (PrivilegesRequired=lowest, HKCU, {localappdata}\VoxFlow).
;  Wizard sequence: Welcome -> Destination -> Select Additional Tasks ->
;                   Ready -> Installing -> Finished.  NO License page.
;  DATA-SAFETY: install dir holds ~2.3GB user models + voxflow.db. We NEVER
;  add an [UninstallDelete] rule for {app} or recursively delete it. Inno
;  removes only the files it logged at install time.
; ============================================================================

#define AppName    "VoxFlow"
#define AppVersion "3.0.0"
#define Publisher  "Крылов Анатолий Евгеньевич"
#define AppExe     "voxflow.exe"
#define SrcDir     "..\voxflow\src-tauri\target\release"

[Setup]
; Stable AppId — never change (used for upgrade/uninstall matching).
AppId={{B2F1A9E0-7C4D-4E8A-9F3B-1A2C5D6E7F80}
AppName={#AppName}
AppVersion={#AppVersion}
AppPublisher={#Publisher}
VersionInfoVersion=3.0.0.0

; --- Per-user install: no elevation, current user only. ---
PrivilegesRequired=lowest
DefaultDirName={localappdata}\VoxFlow
DefaultGroupName=VoxFlow
DisableProgramGroupPage=yes
DisableWelcomePage=no
ShowLanguageDialog=no

; --- Uninstall presentation ---
UninstallDisplayIcon={app}\voxflow.exe
UninstallDisplayName=VoxFlow

; --- Architecture: x64-compatible only ---
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible

; --- Output ---
OutputDir=Output
OutputBaseFilename=VoxFlow-Setup-{#AppVersion}
Compression=lzma2/ultra64
SolidCompression=yes

; --- Branding / wizard look ---
SetupIconFile=assets\voxflow-setup.ico
WizardStyle=modern dark polar hidebevels includetitlebar
WizardBackImageFile=assets\wizard-back.png
WizardImageFile=assets\wizard-banner.png
WizardSmallImageFile=assets\wizard-small.png

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"
Name: "russian"; MessagesFile: "compiler:Languages\Russian.isl"

[Tasks]
; Desktop shortcut is OPT-IN (unchecked). Renders on the Additional Tasks page
; and is summarized on the Ready page. No autostart task — the app manages its
; own autostart at runtime.
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; Flags: unchecked

[Files]
; Keep prerequisite payloads first: with SolidCompression, ExtractTemporaryFile
; otherwise has to decompress every preceding (including CUDA) file before the
; prerequisite can start. noencryption permits early extraction if installer
; encryption is enabled in a future release; nocompression avoids useless work
; on the already-compressed signed bootstrapper.
Source: "..\voxflow\src-tauri\resources\windows-prerequisites\MicrosoftEdgeWebview2Setup.exe"; Flags: dontcopy noencryption nocompression
Source: "Output\VoxFlowMotion.dll"; Flags: dontcopy noencryption
Source: "assets\document.png"; Flags: dontcopy noencryption
Source: "assets\transfer.png"; Flags: dontcopy noencryption
Source: "assets\shortcut.png"; Flags: dontcopy noencryption
Source: "assets\folder.png"; Flags: dontcopy noencryption
Source: "assets\progress-grad.bmp"; Flags: dontcopy noencryption
; Main executable.
Source: "{#SrcDir}\voxflow.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SrcDir}\transcribe.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SrcDir}\ggml*.dll"; DestDir: "{app}"; Flags: ignoreversion
; App-local Microsoft VC++ CRT/OpenMP. This keeps the per-user install free of a
; VC_redist elevation/UAC step.
Source: "..\voxflow\src-tauri\resources\windows-redist\*"; DestDir: "{app}"; Flags: ignoreversion
; Silero VAD (~2.3 МБ) — берём напрямую из проверенного runtime-каталога.
Source: "..\voxflow\src-tauri\resources\vad\*"; DestDir: "{app}\resources\vad"; Flags: ignoreversion
[InstallDelete]
; Whisper убран (D-065): рантаймы прошлых версий (CUDA ~698 МБ) больше не нужны.
Type: filesandordirs; Name: "{app}\resources\whisper"
Type: filesandordirs; Name: "{app}\resources\whisper-cuda"

[Icons]
Name: "{autoprograms}\VoxFlow"; Filename: "{app}\voxflow.exe"
Name: "{autodesktop}\VoxFlow"; Filename: "{app}\voxflow.exe"; Tasks: desktopicon

[Registry]
; Per-user (HKCU). InstallPath key removed on uninstall via uninsdeletekey.
Root: HKCU; Subkey: "Software\VoxFlow"; ValueType: string; ValueName: "InstallPath"; ValueData: "{app}"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\VoxFlow"; ValueType: string; ValueName: "Version"; ValueData: "{#AppVersion}"
Root: HKCU; Subkey: "Software\VoxFlow"; ValueType: string; ValueName: "Publisher"; ValueData: "{#Publisher}"

[Run]
; Мастер: галочка «Запустить VoxFlow» на последней странице. Тихая установка из
; самого приложения (updater.rs передаёт /SILENT /RELAUNCH=1): приложение
; перезапускается само. Тихая установка без /RELAUNCH — как раньше, ничего не
; запускаем (см. ShouldRelaunch).
Filename: "{app}\voxflow.exe"; Description: "{cm:LaunchProgram,VoxFlow}"; Flags: nowait postinstall; Check: ShouldRelaunch

[Messages]
russian.WelcomeLabel1=Установка VoxFlow
russian.WelcomeLabel2=Диктуйте текст прямо в приложении, в котором работаете.%n%nVoxFlow {#AppVersion} будет доступен только в вашей учётной записи Windows.
russian.ClickNext=Нажмите «Далее», чтобы продолжить.
russian.WizardSelectDir=Папка установки
russian.SelectDirDesc=Выберите, где хранить файлы VoxFlow.
russian.SelectDirLabel3=VoxFlow будет установлен в эту папку
russian.SelectDirBrowseLabel=Чтобы изменить путь, нажмите «Обзор».
russian.WizardSelectTasks=Ярлык на рабочем столе
russian.SelectTasksDesc=VoxFlow можно открыть из меню «Пуск».
russian.SelectTasksLabel2=Как ещё вы хотите запускать VoxFlow?
russian.WizardReady=Всё готово
russian.ReadyLabel1=Проверьте параметры установки VoxFlow.
russian.ReadyLabel2a=Нажмите «Установить» или вернитесь назад, чтобы изменить параметры.
russian.FinishedHeadingLabel=VoxFlow установлен
russian.FinishedLabel=Откройте VoxFlow сейчас или позже из меню «Пуск».
russian.ClickFinish=Нажмите «Завершить», чтобы закрыть окно.
english.WelcomeLabel1=Install VoxFlow
english.WelcomeLabel2=Dictate directly into the app you are using.%n%nVoxFlow {#AppVersion} will be installed for your Windows account only.
english.ClickNext=Click Next to continue.

[CustomMessages]
english.CreateDesktopIcon=Create a desktop shortcut
russian.CreateDesktopIcon=Создать ярлык на рабочем столе
english.WebView2LaunchFailed=Could not start the Microsoft WebView2 Runtime installer (error %1). VoxFlow was not installed.
russian.WebView2LaunchFailed=Не удалось запустить установщик Microsoft WebView2 Runtime (ошибка %1). VoxFlow не установлен.
english.WebView2InstallFailed=Microsoft WebView2 Runtime installation failed (exit code %1). Check the internet connection and try again.
russian.WebView2InstallFailed=Не удалось установить Microsoft WebView2 Runtime (код %1). Проверьте подключение к интернету и повторите попытку.
english.WebView2StillMissing=Microsoft WebView2 Runtime was not detected after installation. VoxFlow was not installed.
russian.WebView2StillMissing=Microsoft WebView2 Runtime не обнаружен после установки. VoxFlow не установлен.

; ============================================================================
[Code]
const
  clPanel = $00332215;
  clCyan = $00F6E362;
  WebView2ClientKey = 'Software\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}';

var
  MotionActive: Boolean;
  TransferLane, TransferFile: TBitmapImage;
  ProgTrack: TPanel;       { fixed-size dark track            }
  ProgClip:  TPanel;       { grows L->R, clips the gradient   }
  ProgGrad:  TBitmapImage; { full-width cyan to blue bitmap  }

{ VISIBILITY GUARD — per-user app must NOT be installed elevated.
  This is a PER-USER install (PrivilegesRequired=lowest): the uninstall entry is
  written to the running user's HKCU. If the user launches the setup "Run as
  administrator", it runs in the ADMINISTRATOR's security context and the entry
  lands in the administrator's profile/HKCU — invisible in the logged-in user's
  "Apps & features" (Параметры -> Приложения). This is the documented cause of
  "installed but not visible". We detect that case and warn (interactive only;
  silent installs are unaffected). IsAdminInstallMode is True only when actually
  running with admin rights — a normal double-click leaves it False (no warning). }
{ [Run]: в мастере — по галочке пользователя; в тихом режиме — только когда
  установку запустил сам VoxFlow с /RELAUNCH=1 (автообновление). }
function ShouldRelaunch(): Boolean;
begin
  if WizardSilent then
    Result := ExpandConstant('{param:RELAUNCH|0}') = '1'
  else
    Result := True;
end;

{ Маркер «установка идёт» (updater.rs) снимает сам установщик: файлы уже
  на месте, а [Run] ещё не перезапустил приложение. По версии exe этого не
  понять — voxflow.exe копируется первым. }
procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssPostInstall then
    DeleteFile(ExpandConstant('{localappdata}\VoxFlow\update-in-progress.json'));
end;

function InitializeSetup(): Boolean;
begin
  Result := True;
  if IsAdminInstallMode and (not WizardSilent) then
    MsgBox(
      'VoxFlow устанавливается ДЛЯ ТЕКУЩЕГО ПОЛЬЗОВАТЕЛЯ (без прав администратора).' + #13#10 + #13#10 +
      'Похоже, установщик запущен «от имени администратора». В этом случае запись об установке попадёт в список приложений АДМИНИСТРАТОРСКОГО профиля и НЕ будет видна в «Приложениях и компонентах» вашего профиля.' + #13#10 + #13#10 +
      'Рекомендуется: закройте установщик и запустите его ОБЫЧНЫМ двойным кликом (без «от имени администратора»).',
      mbInformation, MB_OK);
end;

{ The Evergreen runtime can be installed per-user or per-machine, and EdgeUpdate
  is a 32-bit component on many x64 systems. Check both registry views and both
  scopes before extracting or running the embedded online bootstrapper. }
function WebView2At(RootKey: Integer): Boolean;
var
  Version: String;
begin
  Result := RegQueryStringValue(RootKey, WebView2ClientKey, 'pv', Version);
  if Result then
  begin
    Version := Trim(Version);
    Result := (Version <> '') and (Version <> '0.0.0.0');
  end;
end;

function WebView2RuntimeInstalled(): Boolean;
begin
  Result :=
    WebView2At(HKCU32) or WebView2At(HKCU64) or
    WebView2At(HKLM32) or WebView2At(HKLM64);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Bootstrapper: String;
  ResultCode: Integer;
  Attempt: Integer;
begin
  Result := '';
  if WebView2RuntimeInstalled() then
  begin
    Log('Microsoft WebView2 Runtime detected; bootstrapper skipped.');
    Exit;
  end;

  Log('Microsoft WebView2 Runtime missing; running embedded Evergreen bootstrapper.');
  ExtractTemporaryFile('MicrosoftEdgeWebview2Setup.exe');
  Bootstrapper := ExpandConstant('{tmp}\MicrosoftEdgeWebview2Setup.exe');
  if not Exec(
    Bootstrapper, '/silent /install', ExpandConstant('{tmp}'),
    SW_HIDE, ewWaitUntilTerminated, ResultCode) then
  begin
    Result := FmtMessage(CustomMessage('WebView2LaunchFailed'), [IntToStr(ResultCode)]);
    Exit;
  end;
  if ResultCode <> 0 then
  begin
    Result := FmtMessage(CustomMessage('WebView2InstallFailed'), [IntToStr(ResultCode)]);
    Exit;
  end;

  { EdgeUpdate can publish the registry value a moment after the bootstrapper
    process exits. Wait briefly, then fail closed instead of installing an app
    whose only UI cannot start. }
  for Attempt := 1 to 20 do
  begin
    if WebView2RuntimeInstalled() then
    begin
      Log('Microsoft WebView2 Runtime installed successfully.');
      Exit;
    end;
    Sleep(500);
  end;
  Result := CustomMessage('WebView2StillMissing');
end;

{ Build the custom gradient progress bar over the native gauge. }
procedure BuildProgressBar;
var
  GaugeParent: TWinControl;
begin
  if WizardForm.ProgressGauge = nil then
    Exit;

  { Hide the native gauge — we draw our own. }
  WizardForm.ProgressGauge.Visible := False;
  GaugeParent := WizardForm.ProgressGauge.Parent;
  if GaugeParent = nil then
    Exit;

  { Dark track at the gauge's exact bounds. }
  ProgTrack := TPanel.Create(WizardForm);
  ProgTrack.Parent := GaugeParent;
  ProgTrack.Left := WizardForm.ProgressGauge.Left;
  ProgTrack.Top := WizardForm.ProgressGauge.Top;
  ProgTrack.Width := WizardForm.ProgressGauge.Width;
  ProgTrack.Height := WizardForm.ProgressGauge.Height;
  ProgTrack.BevelOuter := bvNone;
  ProgTrack.BevelInner := bvNone;
  ProgTrack.ParentBackground := False;
  ProgTrack.Color := clPanel;

  { Clipping panel — width = current progress; children clip to it. }
  ProgClip := TPanel.Create(WizardForm);
  ProgClip.Parent := ProgTrack;
  ProgClip.Left := 0;
  ProgClip.Top := 0;
  ProgClip.Width := 0;
  ProgClip.Height := ProgTrack.Height;
  ProgClip.BevelOuter := bvNone;
  ProgClip.BevelInner := bvNone;
  ProgClip.ParentBackground := False;
  ProgClip.Color := clCyan;

  { Full-width gradient bitmap inside the clip. Revealing more of the clip
    reveals more of the cyan to blue gradient. }
  ProgGrad := TBitmapImage.Create(WizardForm);
  ProgGrad.Parent := ProgClip;
  ProgGrad.Left := 0;
  ProgGrad.Top := 0;
  ProgGrad.Width := ProgTrack.Width;
  ProgGrad.Height := ProgTrack.Height;
  ProgGrad.Stretch := True;
  try
    ExtractTemporaryFile('progress-grad.bmp');
    ProgGrad.Bitmap.LoadFromFile(ExpandConstant('{tmp}\progress-grad.bmp'));
  except
    { If extraction/loading fails, fall back to a flat cyan fill so the bar
      still animates. }
    ProgClip.Color := clCyan;
  end;
end;

function WizardArt(Host: TWinControl; Name: String; X, Y, W, H: Integer): TBitmapImage;
begin
  ExtractTemporaryFile(Name);
  Result := TBitmapImage.Create(WizardForm);
  Result.Parent := Host;
  Result.SetBounds(X, Y, ScaleX(W), ScaleY(H));
  Result.BackColor := clNone;
  Result.Stretch := True;
  Result.PngImage.LoadFromFile(ExpandConstant('{tmp}\') + Name);
end;

procedure AddIllustrations;
var
  X, Y: Integer;
begin
  with WizardForm do
  begin
    WizardArt(TasksList.Parent, 'shortcut.png', TasksList.Left,
      TasksList.Top - ScaleY(5), 30, 30);
    TasksList.Width := TasksList.Width - ScaleX(40);
    TasksList.Left := TasksList.Left + ScaleX(40);

    X := ProgTrack.Left + (ProgTrack.Width - ScaleX(280)) div 2;
    Y := ProgTrack.Top + ProgTrack.Height + ScaleY(30);
    TransferLane := WizardArt(ProgTrack.Parent, 'transfer.png', X, Y, 280, 48);
    TransferFile := WizardArt(ProgTrack.Parent, 'document.png', X + ScaleX(36), Y, 30, 48);
  end;
end;

procedure SizeAction(Button: TNewButton);
begin
  Button.Top := Button.Top - ScaleY(11);
  Button.Height := Button.Height + ScaleY(8);
  Button.Width := Button.Width + ScaleX(12);
end;

procedure InitializeWizard;
begin
  if WizardSilent then Exit;
  ExtractTemporaryFile('folder.png');
  with WizardForm.SelectDirBitmapImage do
  begin
    BackColor := clNone;
    PngImage.LoadFromFile(ExpandConstant('{tmp}\folder.png'));
    Stretch := True;
  end;
  with WizardForm do
  begin
    SizeAction(CancelButton);
    SizeAction(NextButton);
    SizeAction(BackButton);
    CancelButton.Left := CancelButton.Left - ScaleX(18);
    NextButton.Left := CancelButton.Left - NextButton.Width - ScaleX(8);
    BackButton.Left := NextButton.Left - BackButton.Width - ScaleX(8);
    ReadyMemo.WordWrap := True;
    ReadyMemo.ScrollBars := ssVertical;
    ReadyMemo.Height := ScaleY(104);
    WelcomeLabel1.Top := ScaleY(65);
    WelcomeLabel2.Top := WelcomeLabel1.Top + WelcomeLabel1.Height + ScaleY(14);
    FinishedHeadingLabel.Top := WelcomeLabel1.Top;
    FinishedLabel.Top := FinishedHeadingLabel.Top + FinishedHeadingLabel.Height + ScaleY(14);
    RunList.Top := FinishedLabel.Top + FinishedLabel.Height + ScaleY(12);
  end;
  BuildProgressBar;
  if ProgTrack <> nil then AddIllustrations;
end;

function StartMotion(Page: HWND; Document, Gradient: String;
  X, Y, W, H, Travel, BX, BY, BW, BH: Integer): Integer;
  external 'StartMotion@files:VoxFlowMotion.dll stdcall delayload';
function MoveFileIcon(Current, Total: Integer): Integer;
  external 'MoveFileIcon@files:VoxFlowMotion.dll stdcall delayload';
procedure StopMotion;
  external 'StopMotion@files:VoxFlowMotion.dll stdcall delayload';

procedure EndMotion;
begin
  if not MotionActive then Exit;
  MotionActive := False;
  TransferFile.Visible := True;
  StopMotion;
end;

procedure CurPageChanged(CurPageID: Integer);
var
  Status: Integer;
begin
  EndMotion;
  if WizardSilent or (CurPageID <> wpInstalling) or (TransferFile = nil) then Exit;
  try
    Status := StartMotion(ProgTrack.Parent.Handle,
      ExpandConstant('{tmp}\document.png'), ExpandConstant('{tmp}\progress-grad.bmp'),
      TransferFile.Left, TransferFile.Top, TransferFile.Width, TransferFile.Height,
      ScaleX(178), ProgTrack.Left, ProgTrack.Top, ProgTrack.Width, ProgTrack.Height);
    Log(Format('DirectComposition start HRESULT: %d', [Status]));
    MotionActive := Status = 0;
    TransferFile.Visible := not MotionActive;
  except
    Log('DirectComposition unavailable: ' + GetExceptionMessage);
  end;
end;

procedure DeinitializeSetup;
begin
  EndMotion;
end;

procedure CurInstallProgressChanged(CurProgress, MaxProgress: Integer);
begin
  if (ProgClip = nil) or (MaxProgress <= 0) then Exit;
  if MotionActive then
  begin
    if MoveFileIcon(CurProgress, MaxProgress) = 0 then Exit;
    EndMotion;
  end;
  { Keep installation usable without DirectComposition or after device loss. }
  ProgClip.Width := MulDiv(ProgTrack.Width, CurProgress, MaxProgress);
  if TransferFile <> nil then
    TransferFile.Left := TransferLane.Left + ScaleX(36) +
      MulDiv(ScaleX(178), CurProgress, MaxProgress);
  WizardForm.Refresh;
end;
