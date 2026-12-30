# ADR-0006：单进程会话编排 + 状态文件 + C ABI

- 状态：已接受
- 日期：2026-12

## 背景

CLI、桌面 UI 与移动壳都需要“启动/停止/查看状态”的统一入口，而不是各自复制一套管线。

## 决策

- `micweave-engine::run_session()` 是唯一的会话入口：接收 `SessionOptions`
  （配置、合成模式、时长、状态文件路径、停止原子标志、可选内存状态槽）。
- 运行期状态写入 JSON 状态文件（默认 `micweave-status.json`），
  字段包含 pid、运行时长、每条路由的 frames/underruns/concealed/设备与热插拔状态、
  tick 延迟分位数、网络与 AEC 状态。
- 嵌入方（FFI）通过 `SessionOptions::status_sink` 直接拿到内存中的状态副本，
  不依赖文件系统。
- `micweave-ffi` 暴露 C ABI：`micweave_session_create/start/status_json/stop/destroy`，
  所有字符串由 `micweave_string_free` 释放。

## 理由

- 单一入口保证 CLI 与移动端行为一致，测试只需覆盖一条路径。
- 状态文件让外部脚本（CI、监控）无需链接库即可观察运行状态。
- C ABI + JSON 让 Kotlin/Swift 壳无需解析自定义二进制格式。

## 替代方案

| 方案 | 否决原因 |
|---|---|
| 每个前端各自 build 管线 | 行为漂移，缺陷需多处修 |
| gRPC / 本地 socket 控制面 | 增加进程与端口管理复杂度，移动端不友好 |
| UniFFI | 生成链路更重，需要额外的构建工具；C ABI 已足够 |

## 后果

- 状态文件是**公开契约**，字段变更需同步文档与 CLI `status` 输出。
- FFI 层必须严格处理空指针与字符串所有权（已有测试覆盖）。
- 会话停止依赖 `AtomicBool` 轮询，最长延迟为一个 tick（20 ms）。
