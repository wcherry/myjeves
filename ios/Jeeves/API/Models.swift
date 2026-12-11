import Foundation

/// A job as `GET /api/jobs` and `GET /api/jobs/{id}` return it.
struct Job: Decodable, Identifiable, Equatable {
    let id: String
    let kind: String
    let status: String
    let source: String
    let prompt: String
    let text: String?
    let error: String?
    let createdAt: String
    let finishedAt: String?
    let scheduled: Bool
    let costUSD: Double?
    let confirmations: [Confirmation]

    enum CodingKeys: String, CodingKey {
        case id = "job_id"
        case kind, status, source, prompt, text, error, scheduled, confirmations
        case createdAt = "created_at"
        case finishedAt = "finished_at"
        case costUSD = "cost_usd"
    }

    var isRunning: Bool { status == "running" }
    /// Runs in the background (research reports and watcher checks).
    var isResearch: Bool { kind == "research" || kind == "watch" }
    var isWatcher: Bool { kind == "watch" }
    /// A scheduled run the user can answer (coach check-ins).
    var canReply: Bool { scheduled && !isWatcher && !isRunning }
    var created: Date? { JeevesDate.parse(createdAt) }

    /// What to show as the answer.
    var answer: String? {
        if let text, !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty { return text }
        if let error { return "Failed: \(error)" }
        return nil
    }
}

/// The account an API token acts for.
struct Me: Decodable, Equatable {
    let username: String
    let displayName: String

    enum CodingKeys: String, CodingKey {
        case username
        case displayName = "display_name"
    }
}

struct JobList: Decodable {
    let jobs: [Job]
}

/// An action waiting for the user's OK.
struct Confirmation: Decodable, Identifiable, Equatable {
    let id: UInt64
    let jobID: String
    let tool: String
    let `class`: String
    let summary: String
    let input: String
    let askedAt: String

    enum CodingKeys: String, CodingKey {
        case id, tool, `class`, summary, input
        case jobID = "job_id"
        case askedAt = "asked_at"
    }
}

struct ConfirmationList: Decodable {
    let confirmations: [Confirmation]
}

/// `POST /api/ask` and `POST /api/confirmations/{id}` reply.
struct StepReply: Decodable, Equatable {
    let jobID: String
    let kind: String
    let status: String
    let text: String
    /// With `status` "needs_confirmation": the action waiting for an OK.
    var confirmation: PendingAction? = nil

    struct PendingAction: Decodable, Equatable {
        let id: UInt64
        var summary: String? = nil
    }

    var needsConfirmation: Bool { status == "needs_confirmation" && confirmation != nil }

    enum CodingKeys: String, CodingKey {
        case jobID = "job_id"
        case kind, status, text, confirmation
    }
}

enum JeevesDate {
    private static let fractional: ISO8601DateFormatter = {
        let f = ISO8601DateFormatter()
        f.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        return f
    }()
    private static let plain = ISO8601DateFormatter()

    /// The server writes RFC 3339 timestamps, with or without fractions.
    static func parse(_ s: String) -> Date? {
        fractional.date(from: s) ?? plain.date(from: s)
    }
}
