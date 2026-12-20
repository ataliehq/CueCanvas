import Foundation
import XCTest
@testable import CueCanvasHost

@MainActor
final class RuntimeControllerTests: XCTestCase {
    func testRuntimeURLsUseLocalhostAndRuntimeServedEditor() {
        let runtime = RuntimeController(keychain: InMemoryKeychainStore())

        XCTAssertEqual(runtime.editorURL.host(), "127.0.0.1")
        XCTAssertEqual(runtime.editorURL.path(), "/editor")
        XCTAssertEqual(runtime.overlayURL.host(), "127.0.0.1")
    }

    func testRuntimeOutputCapturesTokensForEditorAndOverlayURLs() {
        let keychain = InMemoryKeychainStore()
        let runtime = RuntimeController(keychain: keychain)

        runtime.ingestRuntimeOutputLine("CueCanvas runtime listening on http://127.0.0.1:49152")
        runtime.ingestRuntimeOutputLine("Editor token: editor-test")
        runtime.ingestRuntimeOutputLine("Program overlay URL: http://127.0.0.1:49152/overlay/program?token=overlay-test")

        XCTAssertEqual(runtime.status.title, "Running")
        XCTAssertEqual(runtime.port, 49152)
        XCTAssertEqual(runtime.credentials.editorToken, "editor-test")
        XCTAssertEqual(runtime.credentials.overlayToken, "overlay-test")
        XCTAssertEqual(try keychain.read(account: KeychainAccount.overlayToken.rawValue), "overlay-test")
        XCTAssertEqual(
            URLComponents(url: runtime.editorURL, resolvingAgainstBaseURL: false)?
                .queryItems?
                .map(\.name),
            ["editorToken", "overlayToken"]
        )
        XCTAssertEqual(
            URLComponents(url: runtime.overlayURL, resolvingAgainstBaseURL: false)?
                .queryItems?
                .first(where: { $0.name == "token" })?
                .value,
            "overlay-test"
        )
    }

    func testStartLaunchesRuntimeWithAFreePort() {
        let launcher = RecordingLauncher()
        let runtime = RuntimeController(launcher: launcher, keychain: InMemoryKeychainStore())

        runtime.start()

        XCTAssertEqual(runtime.status.title, "Starting")
        XCTAssertNotNil(launcher.launchedPort)
        XCTAssertGreaterThan(launcher.launchedPort ?? 0, 0)
    }

    func testRestartWaitsForExitAndQuitCancelsRestart() async {
        let launcher = RecordingLauncher()
        let runtime = RuntimeController(launcher: launcher, keychain: InMemoryKeychainStore())
        runtime.start()
        runtime.restart()
        runtime.restart()
        XCTAssertEqual(launcher.launches, 1)
        await withCheckedContinuation { continuation in
            launcher.onLaunch = { continuation.resume() }
            launcher.termination?(0)
        }
        launcher.onLaunch = nil
        XCTAssertEqual(launcher.launches, 2)
        runtime.restart()
        let result: Bool = await withCheckedContinuation { continuation in
            let waiting = runtime.stopForQuit { continuation.resume(returning: $0) }
            XCTAssertTrue(waiting)
            launcher.termination?(1)
        }
        XCTAssertEqual(result, false)
        XCTAssertEqual(launcher.launches, 2)
        XCTAssertFalse(runtime.stopForQuit { _ in XCTFail() })
    }

    func testKeychainStoreReadWriteDelete() throws {
        let keychain = InMemoryKeychainStore()

        try keychain.write("secret", account: KeychainAccount.obsPassword.rawValue)
        XCTAssertEqual(try keychain.read(account: KeychainAccount.obsPassword.rawValue), "secret")

        try keychain.delete(account: KeychainAccount.obsPassword.rawValue)
        XCTAssertNil(try keychain.read(account: KeychainAccount.obsPassword.rawValue))
    }
}

final class RecordingLauncher: RuntimeProcessLaunching {
    var launchedPort: Int?
    var launches = 0
    var onLaunch: (() -> Void)?
    var termination: ((Int32) -> Void)?

    func launch(
        port: Int,
        output: @escaping (String) -> Void,
        termination: @escaping (Int32) -> Void
    ) throws -> RuntimeProcessHandle {
        launches += 1
        onLaunch?()
        self.termination = termination
        launchedPort = port
        return RecordingProcessHandle()
    }
}

final class RecordingProcessHandle: RuntimeProcessHandle {
    var isRunning = true

    func terminate() {
        isRunning = false
    }
}

final class InMemoryKeychainStore: KeychainStoring {
    private var storage: [String: String] = [:]

    func read(account: String) throws -> String? {
        storage[account]
    }

    func write(_ value: String, account: String) throws {
        storage[account] = value
    }

    func delete(account: String) throws {
        storage.removeValue(forKey: account)
    }
}
