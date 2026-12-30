import AVFoundation
import SwiftUI

@main
struct MicWeaveApp: App {
    init() {
        configureAudioSession()
    }

    var body: some Scene {
        WindowGroup {
            ContentView()
        }
    }

    /// 后台音频策略：允许在锁屏/切后台后继续收发音频。
    /// 需要 Info.plist 中的 `UIBackgroundModes = audio` 与麦克风用途说明。
    private func configureAudioSession() {
        do {
            let session = AVAudioSession.sharedInstance()
            try session.setCategory(
                .playAndRecord,
                mode: .voiceChat,
                options: [.allowBluetooth, .defaultToSpeaker]
            )
            try session.setActive(true)
        } catch {
            NSLog("AVAudioSession setup failed: %@", error.localizedDescription)
        }
    }
}
