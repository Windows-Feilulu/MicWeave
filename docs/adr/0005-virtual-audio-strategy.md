# ADR-0005：虚拟声卡按平台复用成熟方案，不自研驱动

- 状态：已接受
- 修订：2026-12 按产品要求调整 —— **Windows 由“自研驱动”改为“依赖用户安装的第三方虚拟声卡”**
- 日期：2026-12

## 背景

三个平台对“创建系统级音频端点”的开放程度完全不同：

- Windows：没有用户态 API 可创建音频端点，历史上只有写内核驱动（WDM/APO）一条路；
- Linux：PipeWire 允许用户态创建 `Audio/Source` 与 `Audio/Sink` 节点；
- macOS：需要 HAL 插件（AudioServerPlugIn），必须签名与公证。

## 决策

| 平台 | 方案 | 是否随包分发 |
|---|---|---|
| Windows | 依赖用户安装的第三方虚拟音频设备（推荐 VB-CABLE，兼容 VoiceMeeter、Virtual Audio Cable）；MicWeave 只做端点检测、名称匹配与渲染 | 否 |
| Linux | `pw-loopback` 创建用户态虚拟 mic/sink 对，由 `micweave virtual create` 管理 | 否（系统工具） |
| macOS | BlackHole HAL 插件，通过 Homebrew 引导安装 | 否 |
| Android/iOS | 不提供系统虚拟声卡，仅作采集/播放端点 | — |

MicWeave 自身**不包含任何内核驱动**，安装包只包含应用与快捷方式。

## 理由

- Windows 内核驱动意味着签名、WHQL、蓝屏风险与长期维护成本，与本产品定位不匹配。
- 第三方虚拟声卡已在目标用户群中广泛使用，质量和延迟由厂商负责。
- 检测失败时给出明确安装引导即可满足“可解释的失败”，不需要自己造设备。
- Linux/macOS 的成熟方案同样避免重复造轮子。

## 替代方案

| 方案 | 否决原因 |
|---|---|
| 自研 Windows 虚拟音频驱动（WDM/APO） | 需要 EV 证书、驱动签名、Driver Verifier、蓝屏责任；维护成本极高 |
| 自研 macOS HAL 插件 | 需要签名与公证流程，且与 BlackHole 功能重复 |
| 只在 Linux 提供虚拟麦克风 | 与产品目标（桌面三平台）不符 |
| 自带并重分发 VB-CABLE | 违反其再分发条款，见 [third-party-licenses.md](../third-party-licenses.md) |

## 后果

- Windows 用户必须自行安装第三方设备，**未安装时没有虚拟麦克风**；
  `micweave devices` / `micweave virtual list` / `micweave virtual backend status`
  会如实报告检测结果并给出 VB-CABLE 下载页。
- 无需驱动签名、无需 Driver Verifier；发布物不触发内核级兼容性问题。
- 第三方设备的延迟与稳定性不在本项目控制范围内，文档中明确边界
  （[virtual-audio.md](../virtual-audio.md)）。
- Windows 的虚拟麦克风端到端链路必须在装有 VB-CABLE 的机器上验证（排程 `5.4`、`7.10`）。
