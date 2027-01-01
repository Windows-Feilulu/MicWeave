# 安装指南

## 1. 系统要求

| 平台 | 最低版本 | 说明 |
|---|---|---|
| Windows | Windows 10 1809+ (x64 / ARM64) | 需要用户另装第三方虚拟声卡才有虚拟麦克风 |
| Linux | 带 PipeWire 的发行版（x64 / ARM64） | 虚拟设备依赖 `pw-loopback` |
| macOS | 12+（Apple Silicon / Intel） | 虚拟设备依赖 BlackHole |
| Android | 8.0+ (API 26+) | 仅采集/播放端点，无虚拟声卡 |
| iOS | 15+ | 仅采集/播放端点，无虚拟声卡 |

MicWeave **不安装任何内核驱动**。安装包只包含应用二进制与快捷方式。

## 2. 从源码构建

### 2.1 通用前置

```bash
git clone <repo> && cd MicWeave
cargo build --release -p micweave-cli
cargo build --release -p micweave-gui      # 桌面图形界面（eframe/egui）
# 产物：target/release/micweave（Windows 为 micweave.exe）、target/release/micweave-gui
```

Rust 版本由 `rust-toolchain.toml` 固定，MSRV 1.82。

### 2.2 各平台构建依赖

| 平台 | 依赖 | 安装 |
|---|---|---|
| Linux | ALSA 开发头文件、pkg-config；GUI 还需 `libxkbcommon-dev libwayland-dev libgl1-mesa-dev` | `sudo apt install libasound2-dev pkg-config libxkbcommon-dev libwayland-dev libgl1-mesa-dev` |
| macOS | Xcode Command Line Tools | `xcode-select --install` |
| Windows | MSVC 工具链 | 安装 “Desktop development with C++” |

Android / iOS 的 Rust 目标：

```bash
rustup target add aarch64-linux-android armv7-linux-androideabi   # Android
rustup target add aarch64-apple-ios aarch64-apple-ios-sim          # iOS
cargo check -p micweave-core -p micweave-transport -p micweave-ffi --target aarch64-linux-android
```

### 2.1 打包 Android APK 需要额外工具

| 组件 | 版本 | 获取方式 |
|---|---|---|
| Android SDK | `platforms;android-34`、`build-tools;36.0.0`、`platform-tools`、`cmake;3.22.1` | <https://developer.android.com/studio> 或 cmdline-tools 的 `sdkmanager` |
| Android NDK | 27.0.12077973 | `sdkmanager "ndk;27.0.12077973"` |
| JDK | **17** | AGP 9.5 最低要求 JDK 17；不要用系统自带的新版 JDK，显式指向 JDK 17 |
| Gradle | 9.9.4 | `mobile/android/gradlew` 已附带 wrapper（AGP 9.5.3 要求 >= 9.6.0） |
| cargo-ndk | 最新 | `cargo install cargo-ndk` |

还需要先用 NDK 编译静态 `libopus.a`（`audiopus_sys` 交叉编译时的已知问题），
完整命令见 [platform-matrix.md](platform-matrix.md) 5.2。设置好 `ANDROID_HOME`、
`ANDROID_NDK_HOME`、`JAVA_HOME` 后执行：

```powershell
cd mobile/android
.\gradlew.bat assembleDebug     # 或 assembleRelease / bundleRelease
```

## 3. 虚拟声卡（桌面三平台）

**Windows 必须自行安装第三方虚拟声卡**，否则只有扬声器/loopback 能力：

1. 下载 VB-Audio Virtual Cable：<https://vb-audio.com/Cable/>（也可用 VoiceMeeter、
   Virtual Audio Cable）。
2. 以管理员权限运行安装程序，重启系统。
3. 验证：`micweave virtual list` 应显示
   `CABLE Input (VB-Audio Virtual Cable)` 与 `CABLE Output (VB-Audio Virtual Cable)`。
4. 在会议/录音软件里把麦克风选为 **CABLE Output**。

Linux：

```bash
sudo apt install pipewire pipewire-bin
micweave virtual create
micweave virtual list
```

macOS：

```bash
micweave virtual backend install      # brew install blackhole-2ch
sudo killall coreaudiod               # 或重启
micweave virtual list
```

细节、卸载方式与合规说明见 [virtual-audio.md](virtual-audio.md)。

## 4. 安装包（发布物）

| 平台 | 产物 | 说明 |
|---|---|---|
| Windows | `MicWeave-<版本>-x64-setup.exe` | Inno Setup 安装器，含 `micweave-gui.exe` 与 `micweave.exe`；仅应用与快捷方式；安装结束时提示安装 VB-CABLE |
| macOS | `MicWeave-<版本>.pkg` | 承载 `micweave` 与 `micweave-gui`；不含 BlackHole |
| Linux | `micweave_<版本>_amd64.deb`、`MicWeave-<版本>-x86_64.AppImage` | 含 GUI 与 CLI；deb 声明 `pipewire` 依赖 |
| Android | `app-debug.apk`、`app-release.apk`、`app-release.aab` | 均可安装；未提供自备 keystore 时 release 用 AGP 调试证书签名（上架前需换正式证书） |

打包脚本位于 `packaging/`：`windows/build-installer.ps1`（读 `Cargo.toml` 的
`[workspace.package] version` 后调用 `windows/MicWeave.iss`）、`linux/build-deb.sh`、
`linux/build-appimage.sh`、`macos/build-pkg.sh`，
可在本地或 CI 执行；四个脚本都只打包 GUI，先执行
`cargo build --release -p micweave-gui`。版本号只有一个来源（`Cargo.toml` 的
workspace version），四个平台的产物名都由它派生，不要在打包脚本里写死版本。
CLI（`micweave`）不是发布物，需要校准时用
`cargo build --release -p micweave-cli` 临时构建。

## 5. 可选的 AEC 组件（LocalVQE）

LocalVQE 推理库与模型**不随安装包分发**：

1. 按 LocalVQE 官方说明获取 `libpylocalvqe` 动态库并放到系统库路径（或同目录）。
2. 获取模型目录（推荐 `v1.4-AEC`）。
3. 验证：`micweave aec probe --model <模型目录>` 应显示
   `"selected_engine": "localvqe"`；否则会回退 `nlms`。

## 6. 安装后验证

```bash
micweave devices                                          # 设备与平台能力
micweave check --config micweave.toml                     # 配置校验
micweave start --preset local-loopback --synthetic --duration-secs 3   # 无设备自检
micweave aec bench --frames 200                           # AEC 预算
micweave latency --seconds 3                              # 延迟报告
```

真实链路自检：`micweave start --preset local-loopback --duration-secs 10`，
确认能听到自己的声音且无爆音/断续。

## 7. 卸载

- Windows：控制面板卸载 MicWeave；第三方虚拟声卡用厂商卸载程序单独移除。
- macOS：删除应用程序；`micweave virtual backend uninstall` 移除 BlackHole。
- Linux：`sudo apt remove micweave`；`micweave virtual destroy` 移除残留节点。
