import SwiftUI

@main
struct CueCanvasHostApp: App {
    @NSApplicationDelegateAdaptor(HostDelegate.self) private var delegate
    private var runtime: RuntimeController { delegate.runtime }

    var body: some Scene {
        WindowGroup("CueCanvas", id: "main") {
            ContentView(runtime: runtime)
                .frame(minWidth: 1100, minHeight: 720)
        }
        .commands {
            CommandGroup(replacing: .newItem) {}
            CommandGroup(after: .newItem) {
                Button("Open...") {
                    runtime.openProjectWithPanel()
                }
                .keyboardShortcut("o", modifiers: .command)

                Button("Save") {
                    runtime.saveCurrentProject()
                }
                .keyboardShortcut("s", modifiers: .command)

                Button("Save As...") {
                    runtime.saveProjectWithPanel()
                }
                .keyboardShortcut("s", modifiers: [.command, .shift])
            }
            CommandGroup(after: .appInfo) {
                Button("Restart Runtime") {
                    runtime.restart()
                }
                .keyboardShortcut("r", modifiers: [.command, .shift])
            }
        }

        Settings {
            SettingsView(runtime: runtime)
        }
    }
}

@MainActor
final class HostDelegate: NSObject, NSApplicationDelegate {
    let runtime = RuntimeController()

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        let waiting = runtime.stopForQuit { success in
            if !success {
                let alert = NSAlert()
                alert.messageText = "Runtime stopped with an error"
                alert.informativeText = "The latest recovery snapshot may be incomplete."
                alert.runModal()
            }
            sender.reply(toApplicationShouldTerminate: true)
        }
        return waiting ? .terminateLater : .terminateNow
    }
}
