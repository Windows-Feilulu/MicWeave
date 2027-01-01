# 平台支持矩阵

本文件是 CLI 错误信息中引用的路径，用于说明各平台“能做什么、不能做什么、验证到什么程度”。

## 1. 能力矩阵

| 项目 | Windows | Linux | macOS | Android | iOS |
|---|---|---|---|---|---|
| 构建与测试 | ✅ CI + 本地 | ✅ CI | ✅ CI | ⚠️ 本机交叉编译 + Gradle 出 APK/AAB（无真机） | ⚠️ 仅 `cargo check` 交叉检查 |
| 麦克风采集 | ✅ CPAL/WASAPI | ✅ CPAL/PipeWire | ✅ CPAL/Core Audio | ⚠️ CPAL/oboe（AAudio）已接线，缺真机验证 | ⚠️ 外壳未完成 |
| 扬声器播放 | ✅ | ✅ | ✅ | ⚠️ CPAL/oboe（AAudio）已接线，缺真机验证 | ⚠️ 外壳未完成 |
| 系统 loopback | ✅ WASAPI loopback | ⚠️ 通过 `pw-record` 捕获 `<sink>.monitor`（已实现，缺真机验证） | ⚠️ BlackHole 作为输入设备（已实现，缺真机验证） | ❌ AAudio 只能采集本应用自己播放的内容（`AAUDIO_INPUT_PRESET_*` 无系统混音），系统声音需 MediaProjection + PlaybackCapture，本轮不做 | ❌ |
| 虚拟麦克风 | ⚠️ 第三方设备（VB-CABLE 等） | ⚠️ `pw-loopback`（缺真机验证） | ⚠️ BlackHole | ❌ 系统不允许应用注册虚拟输入设备 | ❌ |
| 随包分发的驱动 | 无 | 无 | 无 | 无 | 无 |
| FFI | ✅ `micweave-ffi` | ✅ | ✅ | ✅ 可链接（含 `micweave_android_init_audio`） | ✅ 可链接 |
| 网络角色（客户端/服务端） | ✅ 两者皆可 | ✅ 两者皆可 | ✅ 两者皆可 | ✅ 两者皆可（`role` 由 UI 切换） | ✅ 两者皆可 |
| 界面语言 | 中文/英文，跟随系统 + 手动切换 | 同左 | 同左 | 中文/英文，跟随系统 + 手动切换 | 待实现 |

图例：✅ 已实现且在本机/CI 验证；⚠️ 已实现但依赖外部设备或缺少真机验证；❌ 平台不支持。

### 1.1 客户端 / 服务端角色

传输层角色是配置项 `transport.role`（`connect` / `listen` / `auto`），与操作系统无关，
因此**五个平台都能当客户端或服务端**：

| 角色 | 行为 | 端点约束 |
|---|---|---|
| `connect`（客户端） | 主动 `connect` 到 `transport.peer`，完成握手后全双工收发 | 必须配置 `transport.peer` |
| `listen`（服务端） | 在 `transport.bind` 上等待握手，对端地址从握手学习 | 不得配置 `transport.peer` |
| `auto`（默认） | 有 `peer` 即 `connect`，否则 `listen` | 兼容旧配置 |

无论哪种角色，连接建立后都是全双工：服务端同样可以把音频发回它学到的对端，
因此 `sink = network` 的路由在 `listen` 角色下也合法（客户端地址未知时才报错）。
桌面端在 GUI「传输 / 角色」里切换，CLI 用 `start --role listen|connect`，
Android 在界面上选择角色。会话状态文件的 `network` 段新增 `role` 与 `connected` 字段。

## 2. CLI 行为差异

| 命令 | Windows | Linux | macOS | 移动端 |
|---|---|---|---|---|
| `devices` | 列出 WASAPI 端点 | 列出 PipeWire/ALSA 端点 | 列出 Core Audio 设备 | 仅 FFI，不提供 CLI |
| `virtual create` | 报告第三方设备端点（不创建） | 启动 `pw-loopback` | 报告 BlackHole 设备（不创建） | 明确报错：不支持 |
| `virtual destroy` | 提示用厂商卸载程序 | `kill` 记录的 pid | 提示用 `backend uninstall` | 明确报错 |
| `virtual list` | 检测结果 + 已创建的记录 | 同左 | 同左 | 明确报错 |
| `virtual backend install` | 打印 VB-CABLE 安装引导 | 提示安装 pipewire | `brew install blackhole-2ch` | 明确报错 |
| `start --preset speaker-to-*` | ✅ WASAPI loopback | ⚠️ `pw-record --target <sink>.monitor`（`MICWEAVE_LOOPBACK_SINK` 可指定 sink） | ⚠️ BlackHole 输入设备（未安装时给出安装引导） | 配置校验拒绝（无系统 loopback） |
| `calibrate` | ✅ 合成回环；真实设备取决于是否有扬声器/麦克风 | 同左 | 同左 | 不提供 CLI |

> 说明：Linux 的 loopback 采集依赖 PipeWire 的 `pw-record`，macOS 依赖已安装的
> BlackHole（`micweave virtual backend install`）。两处实现均在 CI 编译与单元测试覆盖，
> 但**尚未在真机上完成端到端验收**，因此排程 `3.6`、`3.7`、`5.10` 仍标注为未完成。
> 采集到的系统声音同时会作为 AEC 的 far-end reference 使用。
>
> `micweave calibrate` 的回声时间校准算法（GCC-PHAT 白化互相关 + 多峰候选 + 多轮投票）在任何
> 平台都能用 `--synthetic` 验证；真实设备的回环延迟必须由本机扬声器 + 麦克风（或对端回传）实测，
> 无可用设备时 CLI 会返回明确的设备错误而不是给出伪造数值。

## 3. 虚拟声卡策略对比

| 平台 | 方案 | 是否随包分发 | 签名/公证 | 用户操作 |
|---|---|---|---|---|
| Windows | VB-CABLE / VoiceMeeter / Virtual Audio Cable | 否 | 不适用（无驱动） | 自行安装并重启 |
| Linux | PipeWire `pw-loopback` | 否（系统自带工具） | 不适用 | 安装 pipewire-bin，执行 `virtual create` |
| macOS | BlackHole HAL 插件 | 否（Homebrew 安装） | BlackHole 官方已签名公证 | `virtual backend install` + 重启 coreaudiod |
| Android/iOS | 无 | — | — | 不提供 |

## 4. CI 覆盖

`.github/workflows/ci.yml`：

- `fmt` / `clippy`：Linux，`-D warnings`。
- `test`：ubuntu / windows / macos 三平台 `cargo build --workspace --all-targets` +
  `cargo test --workspace --all-targets`，外加合成链路延迟报告与会话冒烟测试（无需声卡）。
  这是唯一保留的“编译”用途——测试需要完整 workspace（含 GUI）才能跑。
- `android`：调用可复用工作流 `.github/workflows/android.yml`，真实产出 APK/AAB
  （SDK 34 + build-tools 36 + cmake 3.22.1 + NDK r27 + JDK 17 + 自编译 libopus +
  Gradle 9.9.4 + AGP 9.5.3）。
- `docs`：`cargo doc --workspace --no-deps`，`RUSTDOCFLAGS=-D warnings`。

`.github/workflows/release.yml`（tag `v*` 或手动）：桌面三平台都只构建
`cargo build --release -p micweave-gui`，安装包**只包含 GUI**。CLI（`micweave`）不再是发布物，
只在跑测试（CI 冒烟 / latency 预算）或用户要校准（`micweave calibrate-peer`）时用
`cargo build -p micweave-cli` 临时构建：

| 平台 | 产物 | 签名 |
|---|---|---|
| Windows | `dist/MicWeave-<ver>-x64-setup.exe`（只装 GUI 与快捷方式） | 未做代码签名 |
| Linux | `dist/micweave_<ver>_amd64.deb`、`MicWeave-<ver>-x86_64.AppImage`（只装 GUI） | — |
| macOS | `dist/MicWeave-<ver>.pkg`（只装 `micweave-gui`） | 需 `PRODUCTSIGN_IDENTITY`/`NOTARY_PROFILE`，未配置则未签名 |
| Android | release APK（debug APK 仅本地/自动化用） | 未提供自备 keystore 时 release 用 AGP 调试证书签名；上架需正式证书（四要素环境变量） |

iOS 故意不在矩阵里：没有 Apple 开发者证书与 provisioning profile，`cargo check`
也不能证明 IPA 可用，因此不构建、不发布。

未纳入 CI（环境阻塞）：

- 真实声卡设备测试、24 小时稳定性、跨平台真机矩阵、Android 真机安装验证、iOS IPA 打包、
  macOS 公证。这些需要专用硬件、签名证书与长时运行环境。
  （Android APK/AAB 已在本机手工验证，见第 5 节。）

## 5. Android 构建链（已在本机打通）

### 5.1 工具链

| 组件 | 版本 | 说明 |
|---|---|---|
| Android SDK | cmdline-tools 12.0 | `platform-tools`、`platforms;android-34`、**`build-tools;36.0.0`**（AGP 9.5 的硬性最低版本）、`cmake;3.22.1`、`ndk;27.0.12077973` |
| JDK | 17（OpenJDK 17.0.2） | AGP 9.5 最低要求 JDK 17；系统自带的新版 JDK 不要直接用，显式指向 JDK 17 |
| Gradle | 9.9.4 | `mobile/android/gradlew` 已生成；`distributionUrl` 指向腾讯云镜像，可改回官方源 |
| AGP | 9.5.3 | 只支持 Gradle 9.x，因此与 Gradle 一起升级；Kotlin 由 AGP 内置支持编译（不再应用 `org.jetbrains.kotlin.android`） |
| cargo-ndk | 4.1.2 | `cargo install cargo-ndk` |
| Rust target | `aarch64-linux-android`、`armv7-linux-androideabi` | `rustup target add ...` |

构建前需要设置 `ANDROID_HOME`、`ANDROID_NDK_HOME`、`JAVA_HOME`（不写入仓库）。

### 5.2 一次性准备：交叉编译 libopus

`audiopus_sys` 的 `build.rs` 用构建机（Windows MSVC）的 cfg 判断分支，交叉编译到 Android 时
会去找 crate 内置的 msvc 预编译库，报 `could not find native static library 'opus'`。
因此需要先用 NDK 编译静态 `libopus.a`，构建时通过 `LIBOPUS_LIB_DIR` 指给链接器：

```powershell
# 1) 准备源码（opus 1.4，含 CMakeLists.txt）
curl.exe -L -o opus-1.4.tar.gz https://downloads.xiph.org/releases/opus/opus-1.4.tar.gz
tar.exe -xzf opus-1.4.tar.gz

# 2) 逐 ABI 编译（NDK 的 flags.cmake 用到 IN_LIST，cmake 3.22 需要显式打开该策略）
$toolchain = "$env:ANDROID_NDK_HOME\build\cmake\android.toolchain.cmake"
foreach ($abi in @("arm64-v8a", "armeabi-v7a")) {
  cmake -G Ninja -S .\opus-1.4 -B .\build\opus-$abi `
    "-DCMAKE_TOOLCHAIN_FILE=$toolchain" "-DANDROID_ABI=$abi" "-DANDROID_PLATFORM=android-26" `
    "-DCMAKE_BUILD_TYPE=Release" "-DBUILD_SHARED_LIBS=OFF" "-DCMAKE_POLICY_DEFAULT_CMP0057=NEW"
  cmake --build .\build\opus-$abi --target opus
  # 产物拷到 mobile/android/prebuilt/opus/<abi>/libopus.a（已 gitignore）
}
```

### 5.3 打包

```powershell
cd mobile/android
.\gradlew.bat assembleDebug            # 调试 APK（AGP 自动用调试证书签名）
.\gradlew.bat assembleRelease          # 发布 APK；未提供签名参数时用调试证书签名
.\gradlew.bat bundleRelease            # AAB
```

Gradle 里的 `cargoNdk-<abi>` 任务会先执行 `cargo ndk`（逐 ABI 设置 `LIBOPUS_LIB_DIR`），
把 `libmicweave_ffi.so` 产出到 `app/src/main/jniLibs/<abi>/`，再由 CMake 编译 JNI 桥。

产物（本机实测，见 `dist/android/`）：

| 文件 | 大小 | 签名状态 |
|---|---|---|
| `micweave-0.1.0-debug.apk` | 10.46 MB | AGP 调试证书（`CN=Android Debug`） |
| `micweave-0.1.0-release.apk` | 8.23 MB | 无自备证书 → AGP 调试证书（`CN=Android Debug`，`apksigner verify` 退出码 0，v2 方案） |
| `micweave-0.2.0-release.apk` | 8.70 MB | 同上（`versionCode 2` / `versionName 0.2.0`，`apksigner verify` 通过，v2 方案 true） |
| `micweave-0.2.1-release.apk` | 8.30 MB | 同上（`versionCode 3` / `versionName 0.2.1`，`apksigner verify` 通过，v2 方案 true） |
| `micweave-0.2.2-release.apk` | 8.37 MB | 同上（`versionCode 4` / `versionName 0.2.2`，`apksigner verify` 通过，v2 方案 true） |
| `micweave-0.2.3-release.apk` | 8.38 MB | 同上，改用 Gradle 9.9.4 + AGP 9.5.3 + build-tools 36.0.0（`versionCode 5` / `versionName 0.2.3`，v2 方案 true） |
| `micweave-0.2.4-release.apk` | 8.38 MB | 同上，仅随版本号重建（`versionCode 6` / `versionName 0.2.4`，v2 方案 true） |
| `micweave-0.2.5-release.apk` | 8.38 MB | 同上，仅随版本号重建（`versionCode 7` / `versionName 0.2.5`，v2 方案 true） |

macOS 构建机需要 autoconf/automake/libtool：`audiopus_sys` 把 opus 源码一起打包，其 build.rs
在 unix 上固定执行 `autogen.sh`（`autoreconf -isf`）+ `configure` + `make`，缺工具会以
`autoreconf: command not found` 失败。`release.yml` 的 `package-macos` 已显式 `brew install`
并以 `autoreconf/automake/libtoolize --version` 自检；产物是**静态**链接 libopus 的，
pkg / `.app` 不需要额外携带 opus 库（CI 里用 `otool -L` 断言这一点）。

AAB 由 CI 产出（本地不再保留 `dist/android/*.aab`），未提供自备证书时同样以调试证书签名。

APK 内含 `arm64-v8a` / `armeabi-v7a` 两套 `libmicweave_ffi.so`、`libmicweavejni.so`、
`libc++_shared.so`；`aapt2 dump badging` 已确认 `sdkVersion 26`、`targetSdkVersion 34` 与
`RECORD_AUDIO` / `INTERNET` / `ACCESS_NETWORK_STATE` / `WAKE_LOCK` 四个权限。

### 5.4 发布签名

`app/build.gradle.kts` 从 `local.properties`（不入库）或同名环境变量读取四项：
`MICWEAVE_KEYSTORE`、`MICWEAVE_KEYSTORE_PASSWORD`、`MICWEAVE_KEY_ALIAS`、`MICWEAVE_KEY_PASSWORD`。
四项齐全时 `buildTypes.release` 套用 `signingConfigs.release`；**缺任意一项时退回 AGP 自动生成的
调试证书（`~/.android/debug.keystore`）**，因此 release APK 一定带证书、可直接 `adb install`
（这正是「未包含任何证书」报错的修复点；调试证书仅用于本地/CI 自测，上架前必须换成正式证书）。
**本仓库不包含任何密钥**（`.jks`/`.keystore` 已加入 `.gitignore`），需要正式签名时请自行用
`keytool -genkeypair` 生成证书并通过上述变量注入。

### 5.5 Android 音频后端（AAudio）与平台边界

- Rust 侧：`micweave-audio` 依赖 CPAL，Android 上 CPAL 走 oboe/AAudio。
  CPAL 需要 `JavaVM` 与 `Context`，因此新增 `crates/micweave-audio/src/android.rs`，
  由 `micweave-ffi` 的 `micweave_android_init_audio(java_vm, context)` 注入到 `ndk-context`。
- Kotlin 侧：`MicWeaveBridge.initAudio(applicationContext)` 必须在创建会话之前调用一次；
  `MainActivity` 在 `onCreate` 中调用，并申请 `RECORD_AUDIO` 运行时权限。
- 音频焦点：启动会话前请求 `AUDIOFOCUS_GAIN`（`USAGE_VOICE_COMMUNICATION`），
  收到 `AUDIOFOCUS_LOSS` / `LOSS_TRANSIENT` 时停止会话并释放麦克风。
- **客观限制（不做，已在 UI/文档说明）**：
  - 系统声音采集（loopback）：AAudio 只能拿到本应用自己的输入/输出；采集其他应用的声音需要
    MediaProjection + `AudioPlaybackCapture`（用户每次授权 + 系统限制），不属于本轮范围。
  - 虚拟麦克风：Android 不允许第三方应用注册系统输入设备。
  - 后台持续音频：需要前台服务 + `FOREGROUND_SERVICE_MICROPHONE` 与常驻通知；
    当前实现切后台（`onStop`）即停止会话，避免被系统限制后留下半死状态。
  - 仅打包 `arm64-v8a` / `armeabi-v7a`，未含 x86_64（模拟器需自行加 ABI 并补 target）。
- **验证程度**：交叉编译、JNI 符号导出（`llvm-nm` 可查 `micweave_android_init_audio`）、
  APK/AAB 打包与权限清单均已在本机验证；采集→发送、接收→播放在 MuMu 模拟器上实测通过，
  详见 5.6。

### 5.6 模拟器实测（MuMu，Android 15）

设备：MuMu 模拟器（Android 15 / API 35，`x86_64` + `abilist=x86_64,arm64-v8a,x86`，
通过 houdini 翻译运行 APK 内的 `arm64-v8a` 原生库）。
`adb connect 127.0.0.1:16384`（MuMu 的 NAT 端口转发，见 `vms/*/configs/vm_config.json` 的
`nat.port_forward.adb.host_port`）；guest 地址 `10.0.2.15/24`，宿主（QEMU user-mode NAT 网关）为 `10.0.2.2`。

实测通过项：

| 项目 | 结果 |
|---|---|
| 安装 | debug / release 两个 APK 均 `adb install` 成功 |
| 启动 | 两个包启动后进程存活、`logcat -b crash` 无记录 |
| 权限 | 首次启动弹出「要允许“MicWeave”录音吗？」，授予后 `RECORD_AUDIO` 生效 |
| 界面 | `uiautomator dump` 可见完整中文文案；角色单选默认「服务端（监听）」且对端输入框 `enabled=false` |
| 语言 | 点「语言」按钮在中文 ↔ English 间切换，所有可见文本随即刷新 |
| 设备枚举 | 「查看设备」返回 oboe/CPAL 枚举：2 路 input + 3 路 output（`23117RK66C`，44100 Hz / 2ch） |
| 音频焦点 | `MediaFocusControl: requestAudioFocus() ... USAGE_VOICE_COMMUNICATION` |
| 采集→发送 | Android client（`mic → network`）→ Windows listen（`network → null`）：宿主 `frames=653, samples=626880, dropped_outbound=0`；Android 状态 `role=connect, connected=true`、AEC `nlms-cpu`、`algorithmic_latency_ms≈16.67`、`device_state=ok` |
| 接收→播放 | Windows listen（`test_tone → network`）→ Android client（`network → speaker`）：Android 状态 `frames=986, samples=946560, underruns=0, concealed_frames=515, device_state=ok` |

为跑通上述链路修复的三个问题：

1. **启动即闪退**：`MainActivity` 继承 `AppCompatActivity` 但主题是平台默认主题，抛
   `IllegalStateException: You need to use a Theme.AppCompat theme (or descendant) with this activity.`
   → 新增 `res/values/themes.xml`（`Theme.MicWeave`，父 `Theme.AppCompat.DayNight.NoActionBar`）并在
   manifest 应用。
2. **角色单选失效**：`isChecked` 在 `addView` 之前设置，`RadioGroup` 未登记 id，
   两个 RadioButton 同时 `checked=true`，会话总走 client 分支报「对端地址为空」
   → 改为 `addView` 之后 `check(serverRadio.id)`。
3. **Rust 侧失败对 Android 不可见**：`SessionHandle::spawn` 立即返回，真正失败在后台线程只进
   `tracing`，而 Android 没有 stdio → `micweave-ffi` 新增 `init_android_logging()`
   （`android_logger` + 自定义 `MakeWriter` 把 `tracing` 输出转 `log`），日志可用
   `adb logcat -s micweave` 查看。

**模拟器上的客观限制**（不是实现缺陷）：

- QEMU user-mode NAT 下宿主无法主动连 guest，`adb forward/reverse` 只能转 TCP，而音频走 UDP，
  因此「Android 作服务端接受外部入站」无法在本机验证；测试统一让 Android 作客户端连 `10.0.2.2:47777`。
- MuMu 用独立的 presentation 窗口渲染应用，`adb shell input tap` 注入的是底层桌面，
  点不动应用界面。因此 app 增加 **debug-only 自启动钩子**（`--ez micweave.autostart true
  --es micweave.role connect --es micweave.peer <ip:port> [--es micweave.route play]`），
  仅在 `debuggable` 构建生效，release 包不受影响。用法见 `docs/user-guide.md`。

### 5.7 真机闪退：`DT_NEEDED` 里写进了构建机绝对路径

现象：模拟器（MuMu / houdini 翻译 arm64 库）一切正常，**真机装上后一启动就闪退**。

根因：`app/src/main/cpp/CMakeLists.txt` 之前用
`add_library(micweave_ffi SHARED IMPORTED)` + `IMPORTED_LOCATION` 绝对路径链接 Rust cdylib。
rustc 产出的 `libmicweave_ffi.so` **没有 SONAME**，链接器只能把命令行上的路径原样写进依赖表：

```text
$ llvm-readelf -d lib/arm64-v8a/libmicweavejni.so | grep NEEDED
  NEEDED  Shared library: [D:/Repositories/MicWeave/mobile/android/app/src/main/cpp/../jniLibs/arm64-v8a/libmicweave_ffi.so]
```

真机 bionic 对含 `/` 的 `DT_NEEDED` 按**文件路径**处理，`dlopen("libmicweavejni.so")` 时找不到
`D:/...` 于是抛 `UnsatisfiedLinkError`；该调用发生在 `MainActivity.onCreate` 里
`MicWeaveBridge.initAudio(...)` 触发的类初始化阶段，异常未捕获 → 进程直接退出（无 Java 堆栈）。
MuMu 走 houdini 的 ARM 翻译层，加载器宽松，所以模拟器上从未复现。

修复：改为按文件名链接，让 `DT_NEEDED` 只保留 `libmicweave_ffi.so`（同目录解析）：

```cmake
target_link_directories(micweavejni PRIVATE "${RUST_LIB_DIR}")
target_link_libraries(micweavejni -lmicweave_ffi log)
```

复核（两个 ABI 都必须干净，否则真机仍会闪退）：

```powershell
# 从 APK 里解出 so 后
llvm-readelf -d lib/arm64-v8a/libmicweavejni.so | Select-String NEEDED
# NEEDED: libmicweave_ffi.so / liblog.so / libm.so / libc++_shared.so / libdl.so / libc.so
```

另把 `initAudio` 包进 `try/catch (UnsatisfiedLinkError)`：原生库真加载失败时界面显示
`audio_init_failed` 并写 logcat（`Log.e(TAG, "native libraries failed to load")`），不再闪退。
用户侧自查命令：`adb logcat | findstr /i "UnsatisfiedLinkError dlopen"`。

当前 ADB 连接方式（MuMu 改成「网络桥接 + 远程连接」后）：
`adb devices` 为空，`127.0.0.1:16384` 也不再监听；先让 MuMu 自己完成连接
（`MuMuManager.exe adb -v 0 -c "connect"`，VM 刚启动时会返回 `vm not ready`，等 40–60 秒重试），
之后平台自带 adb 即可 `adb connect 127.0.0.1:16384`，设备显示为
`127.0.0.1:16384  device  product:manet model:23117RK66C`。
网桥模式下 guest 走 DHCP 上 LAN，宿主侧没有再暴露可连端口，故**不能**用真实局域网 IP 直连。

### 5.8 通话式交互模型与模拟器联调限制

会话配置固定两条路由（`mic → [aec] → network`、`network → speaker|virtual_mic`），
「客户端 / 服务端」只决定谁 `connect`、谁 `listen`；是否发送由
`micweave_session_set_capture()` 在运行中开关，因此切换采集方向不需要重建会话、也不打断握手。
对端是否在采集由 `network.peer_active` 反映（`rx_frames` 增加且最近 1 秒内还有包）。

本机已用**两个 Windows 进程**验证该模型（`127.0.0.1` 上 server `listen` + client `connect`）：

```text
client: routes[mic-to-network] frames=400 → server: routes[network-to-speaker] frames=400
        network{role=connect, peer=127.0.0.1:47792, rx_frames=…}
```

模拟器侧的**联调限制**（2026-12-31 复测，MuMu 已切回本地 NAT）：
模拟器到宿主的 ICMP 与 `nc -u` 手工发包都能到达（`10.0.2.2` 经 NAT 映射到宿主回环，实测收到），
但本引擎的握手包始终没有出现：Android 侧 `connect` 5 秒后 `Error::Timeout`，
宿主 `accept` 10 秒超时；抓包确认宿主 47777 没有任何来自模拟器的报文，
而模拟器 `/proc/net/udp` 里能看到应用（uid 10053）的 UDP 套接字已绑定。
同一引擎在两个 Windows 进程之间（`127.0.0.1`）完全可以建立会话并双向传输（见上），
因此判断问题在模拟器/虚拟网卡一侧而非本仓库代码。
因此「手机 ↔ 电脑」端到端链路与「电脑外放 → 手机录音 → 回传」的回声校准
**本轮仍未能完成验证**；GUI/CLI 侧的真实链路校准入口已就绪：
`micweave calibrate-peer --bind 0.0.0.0:47777 --rounds 3`（等对端连接并采集后自动测量，
无回传数据或检测不到校准音会明确报错）。

Android 侧本轮已验证：安装/启动无崩溃、可读状态文本（非 JSON）、
连接失败横幅（`连接失败：operation timed out`，来自会话线程的 `last_error`）、
`连接 / 断开 / 开始采集` 按钮与默认「未连接」状态。
客户端使用 `bind = "0.0.0.0:0"` 临时端口，服务端固定监听 47777。

