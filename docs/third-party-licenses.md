# 第三方许可证与分发策略

本文档对应开发排程 `0.7` 与 `8.7`：MicWeave 自身以 **Apache-2.0** 发布，
下面是全部直接依赖、可选组件与外部设备的分发边界。

## 1. 直接依赖（随二进制分发）

| 组件 | 版本 | 许可证 | 用途 | 分发义务 |
|---|---|---|---|---|
| CPAL | 0.15.3 | Apache-2.0 | 跨平台音频 I/O | 保留版权与许可证文本 |
| rtrb | 0.3 | MIT / Apache-2.0 | 无锁 SPSC 队列 | 同上 |
| audiopus | 0.2 | Apache-2.0 | Opus 绑定 | 同上 |
| libopus | 随 audiopus | BSD-3-Clause | Opus 编解码本体 | 保留版权声明与免责条款 |
| Tokio | 1.x | MIT | 网络与控制面异步运行时 | 保留版权与许可证 |
| serde / serde_json | 1.x | MIT / Apache-2.0 | 配置与状态序列化 | 同上 |
| toml | 0.8 | MIT / Apache-2.0 | 配置解析 | 同上 |
| thiserror / anyhow | 2.x / 1.x | MIT / Apache-2.0 | 错误类型 | 同上 |
| clap | 4.x | MIT / Apache-2.0 | CLI 解析 | 同上 |
| tracing / tracing-subscriber | 0.1 / 0.3 | MIT | 日志 | 同上 |
| hmac / sha2 | 0.12 / 0.10 | MIT / Apache-2.0 | 握手 HMAC-SHA256 | 同上 |
| libloading | 0.8 | ISC | 动态加载 LocalVQE 桥接库 | 同上 |
| ctrlc | 3.x | MIT / Apache-2.0 | Ctrl-C 优雅停止 | 同上 |

发布前执行 `cargo install cargo-about` 或 `cargo deny check licenses` 可生成完整清单；
本表只列直接依赖，传递依赖由其自身许可证约束。

## 2. 可选组件（**不随仓库/安装包分发**）

| 组件 | 许可证 | 分发策略 |
|---|---|---|
| LocalVQE 推理引擎（C++/GGML）与模型权重 | Apache-2.0 | 不放入仓库，不打包进安装包。用户按文档自行获取 `libpylocalvqe` 与模型目录，通过 `--model` 指定路径；缺失时自动回退内置 NLMS |
| CUDA 运行时（GPU 后端） | NVIDIA EULA | 由用户自行安装驱动与运行时；MicWeave 不重分发 |
| BlackHole（macOS HAL 插件） | GPL-3.0 | 不重分发。`micweave virtual backend install` 通过 Homebrew 安装官方构建，用户接受其许可证 |
| VB-Audio Virtual Cable（Windows） | 厂商免费软件，禁止再分发 | 不重分发。文档与 CLI 只提供下载链接与安装引导 |
| VoiceMeeter / Virtual Audio Cable | 各自厂商许可 | 同上，仅检测与引导 |
| PipeWire 工具（`pw-loopback` 等） | MIT | 使用系统已安装的包，不重分发 |

**为什么这样处理**：把 GPL-3.0 组件（BlackHole）或禁止再分发的免费软件（VB-CABLE）
打包进安装包会改变其分发条件；模型权重体积大且更新频繁。通过“检测 + 引导”既满足
合规，也让用户拿到厂商签名版本。

## 3. 仓库内容边界

`.gitignore` 与打包脚本共同保证以下内容**不进仓库、不进安装包**：

- `*.onnx` / `*.gguf` / `*.bin` 等模型权重；
- `libpylocalvqe*` / `localvqe*` 桥接库；
- 任何第三方虚拟声卡安装程序（`VBCABLE_Setup*.exe`、`BlackHole*.pkg`）；
- 测试录音与 `*.raw` / `*.wav` 调试文件。

## 4. 商标与命名

- 文档中出现的 VB-CABLE、VoiceMeeter、Virtual Audio Cable、BlackHole、PipeWire
  均为其各自所有者的商标，仅用于说明兼容性，不表示背书关系。
- 产品名与虚拟设备名使用 `MicWeave Virtual Mic`，避免与第三方设备名冲突。

## 5. 发布检查清单

- [ ] 安装包内只包含 MicWeave 自身二进制与快捷方式。
- [ ] 本文件与 Apache-2.0 许可证文本随发布物提供。
- [ ] 不含内核驱动文件（`.sys` / `.inf` / `.cat`）。
- [ ] 不含模型权重与第三方虚拟声卡安装程序。
- [ ] 项目根目录的 `Cargo.toml` 中 `license = "Apache-2.0"` 与实际发布一致。
