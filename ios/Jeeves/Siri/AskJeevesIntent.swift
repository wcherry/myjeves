import AppIntents
import UIKit

/// "Hey Siri, ask Jeeves": Siri asks what you'd like, Jeeves answers out
/// loud. Uses the connection the app already has; nothing to set up.
struct AskJeevesIntent: AppIntent {
    static let title: LocalizedStringResource = "Ask Jeeves"
    static let description = IntentDescription(
        "Ask Jeeves a question or give it a task, like turning on the lights, and hear the answer.")
    static let openAppWhenRun = false

    @Parameter(title: "Request", requestValueDialog: IntentDialog("What would you like?"))
    var request: String

    static var parameterSummary: some ParameterSummary {
        Summary("Ask Jeeves \(\.$request)")
    }

    func perform() async throws -> some IntentResult & ProvidesDialog {
        guard let connection = ConnectionStore.load() else {
            return .result(dialog: IntentDialog(stringLiteral: SiriAsk.notConnected))
        }
        let client = JeevesClient(connection: connection)
        let siri = SiriAsk(
            ask: { try await client.askAloud($0, timeout: SiriAsk.wait) },
            answer: { try await client.answer(confirmation: $0, allow: $1, timeout: SiriAsk.wait) },
            confirm: { await confirm($0) },
            isLocked: { await MainActor.run { !UIApplication.shared.isProtectedDataAvailable } })
        let text = await siri.run(request)
        return .result(dialog: IntentDialog(stringLiteral: text))
    }

    /// Siri's yes/no prompt. Saying no (or cancelling) throws.
    private func confirm(_ question: String) async -> Bool {
        do {
            if #available(iOS 18, *) {
                try await requestConfirmation(actionName: .continue, dialog: IntentDialog(stringLiteral: question))
            } else {
                try await requestConfirmation(result: .result(dialog: IntentDialog(stringLiteral: question)))
            }
            return true
        } catch {
            return false
        }
    }
}

/// Registers the phrases with Siri when the app is installed: no Shortcuts
/// app setup. Siri then asks for the request itself ("What would you like?").
struct JeevesShortcuts: AppShortcutsProvider {
    static var appShortcuts: [AppShortcut] {
        AppShortcut(
            intent: AskJeevesIntent(),
            phrases: [
                "Ask \(.applicationName)",
                "Ask \(.applicationName) something",
                "Talk to \(.applicationName)",
                "Tell \(.applicationName)",
            ],
            shortTitle: "Ask Jeeves",
            systemImageName: "bubble.left.and.bubble.right")
    }
}
