import Foundation

/// Swift 侧对 C ABI 的薄封装：只做生命周期与字符串所有权管理，
/// 音频与网络逻辑全部在 Rust 引擎中。
final class MicWeaveSession {
    private var handle: OpaquePointer?
    private(set) var lastStatus: String = ""

    static var version: String {
        guard let raw = micweave_version() else { return "micweave (unknown)" }
        defer { micweave_string_free(raw) }
        return String(cString: raw)
    }

    static func devicesJson() -> String {
        guard let raw = micweave_devices_json() else { return "{}" }
        defer { micweave_string_free(raw) }
        return String(cString: raw)
    }

    static func platformReportJson() -> String {
        guard let raw = micweave_platform_report_json() else { return "{}" }
        defer { micweave_string_free(raw) }
        return String(cString: raw)
    }

    /// 创建会话。失败时返回 nil，并把原因写入 `error`。
    init?(configToml: String, statusPath: String, synthetic: Bool = false) {
        var error: UnsafeMutablePointer<CChar>?
        let created = configToml.withCString { config in
            statusPath.withCString { path in
                micweave_session_create(config, path, synthetic ? 1 : 0, &error)
            }
        }
        if let message = error {
            defer { micweave_string_free(message) }
            NSLog("micweave_session_create failed: %@", String(cString: message))
            return nil
        }
        guard let created else { return nil }
        handle = created
    }

    @discardableResult
    func start() -> Bool {
        guard let handle else { return false }
        return micweave_session_start(handle) == 0
    }

    func lastError() -> String {
        guard let handle, let raw = micweave_session_last_error(handle) else { return "" }
        defer { micweave_string_free(raw) }
        return String(cString: raw)
    }

    var isRunning: Bool {
        guard let handle else { return false }
        return micweave_session_is_running(handle) == 1
    }

    func refreshStatus() -> String {
        guard let handle else { return "{}" }
        guard let raw = micweave_session_status_json(handle) else { return "{}" }
        defer { micweave_string_free(raw) }
        lastStatus = String(cString: raw)
        return lastStatus
    }

    func stop() {
        guard let handle else { return }
        micweave_session_stop(handle)
    }

    deinit {
        guard let handle else { return }
        micweave_session_destroy(handle)
        self.handle = nil
    }
}
