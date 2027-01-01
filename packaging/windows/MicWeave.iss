; MicWeave Windows installer (Inno Setup 6+).
;
; 构建：先 `cargo build --release -p micweave-gui`，再用
;   powershell -File packaging\windows\build-installer.ps1
; 编译本脚本（该脚本从 Cargo.toml 读版本号再调用 ISCC；不要直接 iscc 裸跑）。
; 产物：dist\MicWeave-<version>-x64-setup.exe
;
; 安装包**只包含 GUI**（micweave-gui.exe，无控制台窗口）。CLI（micweave.exe）不是发布物，
; 只在本机/CI 跑测试与 `calibrate-peer` 校准时临时用 `cargo build -p micweave-cli` 构建。
; 重要：安装包只包含应用与快捷方式。虚拟麦克风依赖用户自行安装的第三方虚拟声卡
; （推荐 VB-Audio Virtual Cable），本安装器不包含任何内核驱动，也不需要驱动签名。

#define AppName "MicWeave"
; 版本号**不写死**在脚本里：由 ISCC /DAppVersion=<version> 注入，唯一来源是
; Cargo.toml 的 [workspace.package] version。
; 构建入口：packaging\windows\build-installer.ps1（它读 Cargo.toml 再调用 ISCC）。
; 直接 `iscc MicWeave.iss` 而不传参会在预处理阶段报错，避免再次出现
; 「安装包文件名停在旧版本」这类不一致。
#ifndef AppVersion
  #error AppVersion is not defined: use packaging\windows\build-installer.ps1, or pass /DAppVersion=<version> to ISCC
#endif
#define AppPublisher "MicWeave Contributors"
#define AppGuiExe "micweave-gui.exe"
#define ProjectRoot "..\.."
#define VendorUrl "https://vb-audio.com/Cable/"

[Setup]
AppId={{6E1B2A54-8C63-4C39-9E7A-2A4F1C7D5B10}
AppName={#AppName}
AppVersion={#AppVersion}
AppPublisher={#AppPublisher}
DefaultDirName={autopf}\MicWeave
DefaultGroupName=MicWeave
DisableProgramGroupPage=yes
OutputDir={#ProjectRoot}\dist
OutputBaseFilename=MicWeave-{#AppVersion}-x64-setup
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
; 安装包与 exe 用同一枚图标：源图 packaging/icons/micweave-256.png，
; 由 tools/icons/generate-icons.ps1 生成 packaging/windows/micweave.ico（exe 资源也用它）。
SetupIconFile={#ProjectRoot}\packaging\windows\micweave.ico
UninstallDisplayIcon={app}\{#AppGuiExe}
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
; 音频应用不需要管理员权限；第三方虚拟声卡由用户以管理员身份单独安装。
PrivilegesRequired=lowest
; 许可证与虚拟声卡说明作为普通文档安装到 {app}\docs，不占用 Setup 的
; LicenseFile/InfoAfterFile（这两项只接受 .txt/.rtf）。

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Files]
Source: "{#ProjectRoot}\target\release\{#AppGuiExe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#ProjectRoot}\docs\*.md"; DestDir: "{app}\docs"; Flags: ignoreversion recursesubdirs
Source: "{#ProjectRoot}\CHANGELOG.md"; DestDir: "{app}\docs"; Flags: ignoreversion

[Icons]
Name: "{group}\MicWeave"; Filename: "{app}\{#AppGuiExe}"; WorkingDir: "{app}"
Name: "{group}\虚拟麦克风帮助"; Filename: "{app}\docs\virtual-audio.md"
Name: "{group}\卸载 MicWeave"; Filename: "{uninstallexe}"

[Run]
Filename: "{app}\{#AppGuiExe}"; Description: "启动 MicWeave 图形界面"; Flags: postinstall nowait skipifsilent
Filename: "{#VendorUrl}"; Description: "打开 VB-Audio Virtual Cable 下载页（安装后可获得系统虚拟麦克风）"; Flags: postinstall shellexec nowait skipifsilent

[UninstallDelete]
Type: filesandordirs; Name: "{app}\docs"
