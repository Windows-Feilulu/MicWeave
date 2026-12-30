import SwiftUI

/// 最小移动端 UI：连接状态、启动/停止、实时状态 JSON。
///
/// iOS 只作为采集/播放端点，不提供系统级虚拟声卡与系统 loopback
/// （见 docs/platform-matrix.md）。
struct ContentView: View {
    @State private var session: MicWeaveSession?
    @State private var status: String = MicWeaveSession.version
    @State private var running = false
    @State private var timer: Timer?

    /// 接收远端音频并播放到扬声器 / 耳机。
    private let config = """
    [session]
    name = "ios-endpoint"
    sample_rate = 48000
    channels = 1
    frame_ms = 20

    [transport]
    bind = "0.0.0.0:47777"

    [aec]
    enabled = true
    backend = "cpu"

    [[routes]]
    name = "network-to-speaker"
    source = { kind = "network" }
    sink = { kind = "speaker" }
    """

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            Text("MicWeave").font(.title2).bold()
            Text(running ? "运行中" : "已停止")
                .foregroundColor(running ? .green : .secondary)

            HStack(spacing: 12) {
                Button("启动") { start() }
                    .disabled(running)
                Button("停止") { stop() }
                    .disabled(!running)
                Button("设备") { status = MicWeaveSession.devicesJson() }
            }

            ScrollView {
                Text(status)
                    .font(.system(.caption, design: .monospaced))
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
        }
        .padding()
        .onDisappear { stop() }
    }

    private func start() {
        let path = FileManager.default.temporaryDirectory
            .appendingPathComponent("micweave-status.json").path
        guard let created = MicWeaveSession(configToml: config, statusPath: path) else {
            status = "创建失败：配置或设备不可用"
            return
        }
        session = created
        if created.start() {
            running = true
            timer = Timer.scheduledTimer(withTimeInterval: 0.5, repeats: true) { _ in
                status = created.refreshStatus()
            }
        } else {
            status = created.lastError()
            session = nil
        }
    }

    private func stop() {
        timer?.invalidate()
        timer = nil
        session?.stop()
        session = nil
        running = false
    }
}
