import XCTest

/// Drives the app against a real (test) server: connect, ask, approve,
/// follow a background job. Needs TEST_RUNNER_JEEVES_E2E_URL and
/// TEST_RUNNER_JEEVES_E2E_TOKEN; TEST_RUNNER_JEEVES_E2E_SHOTS (a folder)
/// saves screenshots. The server's model must be scripted for the prompts
/// below (see the README), so this never spends real API money.
final class JeevesUITests: XCTestCase {
    private var env: [String: String] { ProcessInfo.processInfo.environment }
    private let app = XCUIApplication()

    override func setUpWithError() throws {
        continueAfterFailure = false
        try XCTSkipIf(env["JEEVES_E2E_URL"] == nil || env["JEEVES_E2E_TOKEN"] == nil, "no test server configured")
    }

    private func shot(_ name: String) {
        guard let dir = env["JEEVES_E2E_SHOTS"] else { return }
        let png = XCUIScreen.main.screenshot().pngRepresentation
        try? png.write(to: URL(fileURLWithPath: dir).appendingPathComponent("\(name).png"))
    }

    /// Answers iOS's notification permission alert.
    private func allowNotifications() {
        let springboard = XCUIApplication(bundleIdentifier: "com.apple.springboard")
        let allow = springboard.buttons["Allow"]
        if allow.waitForExistence(timeout: 5) { allow.tap() }
    }

    private func ask(_ prompt: String) {
        let field = app.descendants(matching: .any).matching(identifier: "ask").firstMatch
        XCTAssertTrue(field.waitForExistence(timeout: 10))
        field.tap()
        field.typeText(prompt)
        app.buttons["Send"].tap()
    }

    func testConnectAskApproveAndFollowResearch() throws {
        app.launch()
        // A fresh install starts at the connect screen; an earlier run may
        // have left it connected.
        if app.textFields["server"].waitForExistence(timeout: 5) {
            shot("01-connect")
            app.textFields["server"].tap()
            app.textFields["server"].typeText(env["JEEVES_E2E_URL"]!)
            app.secureTextFields["token"].tap()
            app.secureTextFields["token"].typeText(env["JEEVES_E2E_TOKEN"]!)
            app.buttons["Connect"].tap()
            allowNotifications()
            sleep(2)
            shot("01b-connected")
        }

        ask("Hello there")
        XCTAssertTrue(app.staticTexts.containing(NSPredicate(format: "label CONTAINS 'sunny'")).firstMatch
            .waitForExistence(timeout: 20))
        shot("02-answer")

        ask("Please schedule a morning digest")
        let allow = app.buttons["Allow"]
        XCTAssertTrue(allow.waitForExistence(timeout: 20), "confirmation card")
        shot("03-confirmation")
        allow.tap()
        XCTAssertTrue(app.staticTexts.containing(NSPredicate(format: "label CONTAINS 'scheduled the'")).firstMatch
            .waitForExistence(timeout: 20))
        shot("04-allowed")

        ask("Research a 3 day Malta trip")
        XCTAssertTrue(app.staticTexts["Researching in the background…"].waitForExistence(timeout: 20))
        shot("05-researching")
        // The newest report (a server reused between runs keeps older ones).
        let reports = app.buttons.matching(identifier: "Research report")
        let count = reports.count
        let report = reports.element(boundBy: count)
        XCTAssertTrue(report.waitForExistence(timeout: 30))
        report.tap()
        XCTAssertTrue(app.staticTexts["Malta in 3 days"].waitForExistence(timeout: 10))
        shot("06-report")

        app.tabBars.buttons["Jobs"].tap()
        XCTAssertTrue(app.staticTexts["Research a 3 day Malta trip"].waitForExistence(timeout: 10))
        shot("07-jobs")
        app.tabBars.buttons["Settings"].tap()
        shot("08-settings")
    }
}
