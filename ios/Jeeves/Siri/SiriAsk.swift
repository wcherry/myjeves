import Foundation

/// One spoken request, from Siri: sends it, gets the user's OK for actions
/// that need one, and turns every outcome into a sentence Siri can say.
/// The network and Siri's yes/no prompt are passed in, so tests can drive it.
struct SiriAsk {
    /// How long to wait for an answer before handing over to the app. The
    /// server would wait 60 s; Siri shouldn't sit that long.
    static let wait: TimeInterval = 25

    static let notConnected = "Open the Jeeves app and connect it to your server first."

    var ask: (String) async throws -> StepReply
    var answer: (_ confirmation: UInt64, _ allow: Bool) async throws -> StepReply
    /// Asks the user yes or no; false for no, or if they cancel.
    var confirm: (_ question: String) async -> Bool
    /// A locked iPhone doesn't approve actions: that takes Face ID, as on
    /// the notification's Allow button.
    var isLocked: () async -> Bool

    func run(_ prompt: String) async -> String {
        let prompt = prompt.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !prompt.isEmpty else { return "I didn't catch that." }
        do {
            var reply = try await ask(prompt)
            // A job can ask for more than one OK; each answer may lead to the next.
            for _ in 0..<5 {
                guard reply.needsConfirmation, let action = reply.confirmation else { break }
                if await isLocked() {
                    return "\(reply.text.replacingOccurrences(of: " Allow it?", with: "")) Unlock your iPhone and approve it in Jeeves."
                }
                let allow = await confirm(reply.text)
                reply = try await answer(action.id, allow)
            }
            return Self.spoken(reply)
        } catch {
            return Self.spoken(error)
        }
    }

    static func spoken(_ reply: StepReply) -> String {
        if reply.needsConfirmation {
            return "Jeeves is waiting for your OK. Open Approvals in the Jeeves app."
        }
        if reply.status == "running" {
            return reply.kind == "interactive"
                ? stillWorking
                : "I've started on that. You'll get a notification when it's ready."
        }
        let text = reply.text.trimmingCharacters(in: .whitespacesAndNewlines)
        return text.isEmpty ? "Done." : text
    }

    static func spoken(_ error: Error) -> String {
        switch error as? APIError {
        case .timedOut: stillWorking
        case .unauthorized: "Jeeves no longer accepts this iPhone. Open the Jeeves app and connect it again."
        case .offline: "I can't reach your Jeeves server. Is your iPhone on your home network?"
        case .notFound(let text), .server(_, let text): "Jeeves had a problem: \(text)"
        case nil: "Jeeves had a problem: \(error.localizedDescription)"
        }
    }

    private static let stillWorking = "Still working on it. You'll find the answer in the Jeeves app."
}
