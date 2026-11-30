import ReplayKit
import SwiftUI
import UIKit

@main
struct USBMirrorApp: App {
    var body: some Scene {
        WindowGroup {
            ContentView()
        }
    }
}

struct ContentView: View {
    var body: some View {
        VStack(spacing: 28) {
            Text("USB Mirror")
                .font(.largeTitle.bold())

            VStack(alignment: .leading, spacing: 12) {
                Label("Connect the iPad to your PC with a USB cable.", systemImage: "cable.connector")
                Label("Tap the button below and choose Start Broadcast.", systemImage: "record.circle")
                Label("Run usbmirror-probe on the PC.", systemImage: "desktopcomputer")
                Label("Switch to your game. The broadcast keeps running in the background.", systemImage: "gamecontroller")
            }
            .font(.title3)

            BroadcastButton()
                .frame(width: 96, height: 96)

            Text("You can also start it from Control Center: long-press Screen Recording, pick USB Mirror. Stop it from the red indicator in the status bar.")
                .font(.footnote)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
                .frame(maxWidth: 480)
        }
        .padding(32)
    }
}

/// The system broadcast button, preset to this app's extension so the user
/// doesn't have to pick it from a list.
struct BroadcastButton: UIViewRepresentable {
    func makeUIView(context: Context) -> RPSystemBroadcastPickerView {
        let picker = RPSystemBroadcastPickerView(frame: CGRect(x: 0, y: 0, width: 96, height: 96))
        picker.preferredExtension = Self.extensionBundleID()
        picker.showsMicrophoneButton = false
        return picker
    }

    func updateUIView(_ uiView: RPSystemBroadcastPickerView, context: Context) {}

    /// Read from the embedded .appex rather than hard-coded, because
    /// sideloading tools may rewrite bundle identifiers.
    private static func extensionBundleID() -> String? {
        guard let plugins = Bundle.main.builtInPlugInsURL,
              let items = try? FileManager.default.contentsOfDirectory(at: plugins, includingPropertiesForKeys: nil)
        else { return nil }
        return items
            .first { $0.pathExtension == "appex" }
            .flatMap { Bundle(url: $0)?.bundleIdentifier }
    }
}
