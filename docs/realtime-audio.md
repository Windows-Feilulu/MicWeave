# 实时音频编码规范

本文档对应开发排程 `0.4`：音频线程的行为约束，以及项目里用来强制这些约束的机制。
规范对象是**所有跑在音频热路径上的代码**：`AudioSource::read`、`AudioSink::write`、
`ProcessingStage::process`、`RouteRunner::tick` 以及 CPAL 回调。

## 1. 硬性规则

| 编号 | 规则 | 理由 |
|---|---|---|
| R1 | 音频线程**不得加锁**（`Mutex`/`RwLock`/阻塞 channel） | 优先级反转会让回调错过截止时间 |
| R2 | 音频线程**不得堆分配/释放**（`Vec::push`、`Box`、`String`、`format!`） | 分配器可能阻塞，且会触发页错误 |
| R3 | 音频线程**不得 panic**（`unwrap`/`expect`/索引越界/切片越界） | panic 展开或 abort 都会中断音频 |
| R4 | 音频线程**不得做阻塞 I/O**（文件、socket、stdout） | 网络与磁盘抖动不可控 |
| R5 | 所有缓冲在**构造期**预分配，容量上界恒定 | 保证稳态零分配 |
| R6 | 线程间只通过**无锁 SPSC** 传递样本 | `rtrb` 队列，`Send` 但不 `Sync` |
| R7 | 单次 tick 的工作量必须有**上界** | 防止不可控输入（永不耗尽的合成源）拖垮循环 |
| R8 | 跨线程取消/停止只用**原子标志**（`AtomicBool`） | 无锁、可轮询 |

## 2. 代码中的落地方式

- `micweave-core::ringbuf`：`rtrb` 包装，容量构造期固定，`push/pop` 不分配。
- `micweave-core::resample::SincResampler`：内部 history 用 `reserve_frames` 预热；
  稳态 `process_into` 只写入已预留容量。
- `micweave-core::drift::DriftCompensator`：复用同一个重采样器，只更新比例。
- `micweave-engine::session::RouteRunner::tick`：
  - 每次 tick 最多拉取 `MAX_PULLS_PER_TICK = 4` 次源数据，避免“源永远有数据 →
    循环永不退出 → `pending` 无限增长”导致的内存暴涨；
  - 帧缓冲 `pending`/`read_buf`/`ref_buf`/`frame_buf` 全部在 `RouteRunner::new` 里预分配；
  - 网络接收用 `try_recv`（非阻塞），编码输出复用预分配的 `payload` 缓冲；
  - 设备热插拔探测按 `DEVICE_PROBE_INTERVAL = 2 s` 节流，探测失败只影响状态字段。
- `micweave-aec`：`AecStage` 持有固定长度的 mic/reference 环形 staging，
  `bypass` 时直接透传。

## 3. 强制手段

### 3.1 计数分配器审计

`micweave-core::allocation::CountingAllocator` 是全局分配器包装，配合
`begin_audit()` / `end_audit()` 统计区间内的分配次数与字节数。

`crates/micweave-core/tests/realtime_alloc.rs` 把它安装为测试二进制的
`#[global_allocator]`，然后对以下稳态路径做零分配断言：

- SPSC 环形缓冲的 `push_slice` / `pop_slice`；
- `SincResampler::process_into`（预热后）；
- `DriftCompensator::process_into`。

注意：审计标志是**进程全局**的，所以该测试文件只包含一个 `#[test]`，
避免与同二进制内其他分配密集的测试交错。

### 3.2 代码评审清单

提交涉及热路径的改动时逐条确认：

- [ ] 新增的 `Vec`/`Box`/`String` 是否在构造期分配？
- [ ] 是否引入了 `unwrap()`/`expect()`/直接索引？能否改为 `if let`/`get`？
- [ ] 是否在循环里读取一个可能永不耗尽的源？是否受 `MAX_PULLS_PER_TICK` 约束？
- [ ] 是否新增了跨线程锁？能否改为原子标志或 SPSC？
- [ ] 是否在 tick 里调用了日志宏？日志只允许在会话控制面输出。

### 3.3 已知的未覆盖项

- `Miri` 尚未纳入 CI（`rtrb` 的 unsafe 只在单元测试层面验证）。属环境阻塞项，
  已在排程 `7.2` 中标注。
- CPAL 回调内部由第三方 crate 实现，无法保证其零分配；本规范约束的是
  MicWeave 自己的代码路径。

## 4. 反模式示例

```rust
// 错误：在热路径上分配 + 可能 panic
fn process(&mut self, buf: &mut [f32]) -> Result<()> {
    let mut tmp = Vec::with_capacity(buf.len()); // R2 违规
    tmp.extend_from_slice(buf);
    let peak = tmp.iter().cloned().fold(0.0f32, f32::max); // 每次都会遍历，可接受
    let _ = buf[0]; // R3 违规：空切片 panic
    Ok(())
}

// 正确：预分配 + 无 panic
struct Gain { gain: f32 }
impl ProcessingStage for Gain {
    fn process(&mut self, buf: &mut [f32], _format: &AudioFormat) -> Result<()> {
        for s in buf.iter_mut() {
            *s *= self.gain;
        }
        Ok(())
    }
}
```
