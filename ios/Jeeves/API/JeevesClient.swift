import Foundation

enum APIError: Error, LocalizedError, Equatable {
    case unauthorized
    case notFound(String)
    case server(Int, String)
    case offline(String)
    /// No reply within the request's timeout.
    case timedOut

    var errorDescription: String? {
        switch self {
        case .unauthorized:
            "The server didn't accept the API token. It may have been revoked; connect again with a new one."
        case .notFound(let text): text
        case .server(let code, let text): "The server said \(code): \(text)"
        case .offline(let text): "Can't reach Jeeves: \(text)"
        case .timedOut: "Jeeves didn't answer in time."
        }
    }
}

/// The Jeeves HTTP API (`/api/…`) with an API token.
struct JeevesClient {
    let connection: Connection
    var session: URLSession = .shared

    /// The name `/api/ask` stores this app's history under (`api:ios`).
    static let conversation = "ios"

    /// `voice`: the answer will be read out, so ask for short plain speech.
    func ask(_ prompt: String, voice: Bool = false) async throws -> StepReply {
        // The server waits up to `web.api_wait_secs` (60 s) for the answer.
        var body: [String: Any] = ["prompt": prompt, "conversation": Self.conversation]
        if voice { body["voice"] = true }
        return try await send("POST", "/api/ask", body: body, timeout: 90)
    }

    /// A spoken request (Siri): short answers without Markdown, kept in its
    /// own running conversation (`api:siri`).
    func askAloud(_ prompt: String, timeout: TimeInterval) async throws -> StepReply {
        try await send("POST", "/api/ask",
                       body: ["prompt": prompt, "conversation": "siri", "voice": true], timeout: timeout)
    }

    /// Replies to a job (a coach check-in): the reply joins that job's
    /// conversation, so the schedule's next runs see it.
    func reply(_ prompt: String, to jobID: String, timeout: TimeInterval = 90) async throws -> StepReply {
        try await send("POST", "/api/ask", body: ["prompt": prompt, "reply_to": jobID], timeout: timeout)
    }

    func answer(confirmation id: UInt64, allow: Bool, timeout: TimeInterval = 90) async throws -> StepReply {
        try await send("POST", "/api/confirmations/\(id)", body: ["allow": allow], timeout: timeout)
    }

    func jobs(limit: Int = 50, conversation: String? = nil, full: Bool = false) async throws -> [Job] {
        var items = [URLQueryItem(name: "limit", value: String(limit))]
        if let conversation { items.append(URLQueryItem(name: "conversation", value: conversation)) }
        if full { items.append(URLQueryItem(name: "full", value: "true")) }
        let list: JobList = try await send("GET", "/api/jobs", query: items)
        return list.jobs
    }

    func me() async throws -> Me {
        try await send("GET", "/api/me")
    }

    func job(_ id: String) async throws -> Job {
        try await send("GET", "/api/jobs/\(id)")
    }

    func confirmations() async throws -> [Confirmation] {
        let list: ConfirmationList = try await send("GET", "/api/confirmations")
        return list.confirmations
    }

    func registerDevice(apnsToken: String, name: String, environment: String) async throws {
        let _: [String: Bool] = try await send(
            "POST", "/api/devices",
            body: ["apns_token": apnsToken, "name": name, "environment": environment])
    }

    func forgetDevice(apnsToken: String) async throws {
        let _: [String: Bool] = try await send("DELETE", "/api/devices/\(apnsToken)")
    }

    // MARK: - plumbing

    func request(_ method: String, _ path: String, query: [URLQueryItem] = [], body: [String: Any]? = nil,
                 timeout: TimeInterval = 20) throws -> URLRequest {
        var components = URLComponents(url: connection.baseURL.appendingPathComponent(path), resolvingAgainstBaseURL: false)!
        if !query.isEmpty { components.queryItems = query }
        var request = URLRequest(url: components.url!, timeoutInterval: timeout)
        request.httpMethod = method
        request.setValue("Bearer \(connection.token)", forHTTPHeaderField: "Authorization")
        request.setValue("application/json", forHTTPHeaderField: "Accept")
        if let body {
            request.setValue("application/json", forHTTPHeaderField: "Content-Type")
            request.httpBody = try JSONSerialization.data(withJSONObject: body)
        }
        return request
    }

    private func send<T: Decodable>(_ method: String, _ path: String, query: [URLQueryItem] = [],
                                    body: [String: Any]? = nil, timeout: TimeInterval = 20) async throws -> T {
        let request = try request(method, path, query: query, body: body, timeout: timeout)
        let data: Data
        let response: URLResponse
        do {
            (data, response) = try await session.data(for: request)
        } catch let error as URLError where error.code == .timedOut {
            throw APIError.timedOut
        } catch {
            throw APIError.offline(error.localizedDescription)
        }
        let status = (response as? HTTPURLResponse)?.statusCode ?? 0
        guard (200..<300).contains(status) else {
            let message = (try? JSONSerialization.jsonObject(with: data) as? [String: Any])
                .flatMap { ($0["text"] ?? $0["error"]) as? String }
                ?? HTTPURLResponse.localizedString(forStatusCode: status)
            switch status {
            case 401: throw APIError.unauthorized
            case 404: throw APIError.notFound(message)
            default: throw APIError.server(status, message)
            }
        }
        return try JSONDecoder().decode(T.self, from: data)
    }
}
