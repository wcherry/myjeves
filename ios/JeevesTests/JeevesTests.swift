import XCTest
@testable import Jeeves

final class ConnectionTests: XCTestCase {
    let token = "jvs_" + String(repeating: "ab", count: 32)

    func testTypedConnectionsAreNormalised() throws {
        let c = try Connection.make(url: " 10.0.0.184:8100/ ", token: " \(token) ").get()
        XCTAssertEqual(c.baseURL.absoluteString, "http://10.0.0.184:8100")
        XCTAssertEqual(c.token, token)
        XCTAssertEqual(try Connection.make(url: "https://jeeves.tail1234.ts.net", token: token).get().baseURL.host,
                       "jeeves.tail1234.ts.net")
    }

    func testBadInputIsRejected() {
        XCTAssertEqual(Connection.make(url: "ftp://x", token: token), .failure(.badURL))
        XCTAssertEqual(Connection.make(url: "http://", token: token), .failure(.badURL))
        XCTAssertEqual(Connection.make(url: "http://x?y=1", token: token), .failure(.badURL))
        XCTAssertEqual(Connection.make(url: "http://x", token: "password"), .failure(.badToken))
        XCTAssertEqual(Connection.make(url: "http://x", token: "jvs_short"), .failure(.badToken))
    }

    func testQRCodeLinks() throws {
        // As the dashboard writes it (see connect_url in jeeves-web).
        let link = URL(string: "jeeves://connect?url=http%3A%2F%2F10.0.0.184%3A8100&token=\(token)")!
        let c = try XCTUnwrap(Connection.fromLink(link)).get()
        XCTAssertEqual(c.baseURL.absoluteString, "http://10.0.0.184:8100")
        XCTAssertEqual(c.token, token)
        XCTAssertNil(Connection.fromLink(URL(string: "https://example.com/connect")!))
        XCTAssertNil(Connection.fromLink(URL(string: "jeeves://other?url=x")!))
        XCTAssertEqual(Connection.fromLink(URL(string: "jeeves://connect?url=http%3A%2F%2Fx")!), .failure(.badToken))
    }
}

final class MarkdownParserTests: XCTestCase {
    func testBlocks() {
        let md = """
        # Malta

        Three days, **mostly** walking.
        A second line.

        - Valletta
          and the harbour
        - [ ] book ferry
        * Mdina

        2. second
        3. third

        | Day | Where |
        |-----|:------|
        | 1 | Valletta |

        > a quote

        ```
        code here
        ```
        ---
        """
        XCTAssertEqual(MarkdownParser.parse(md), [
            .heading(level: 1, text: "Malta"),
            .paragraph("Three days, **mostly** walking.\nA second line."),
            .bullet(["Valletta and the harbour", "☐ book ferry", "Mdina"]),
            .numbered(start: 2, items: ["second", "third"]),
            .table(header: ["Day", "Where"], rows: [["1", "Valletta"]]),
            .quote("a quote"),
            .code("code here"),
            .rule,
        ])
    }

    func testNotQuiteSyntax() {
        XCTAssertEqual(MarkdownParser.parse("#hashtag and 2024. was a year"), [.paragraph("#hashtag and 2024. was a year")])
        XCTAssertEqual(MarkdownParser.parse("| not | a table |"), [.paragraph("| not | a table |")])
    }
}

final class DecodingTests: XCTestCase {
    func testJobAndConfirmation() throws {
        let json = """
        {"job_id":"j1","kind":"interactive","status":"running","source":"api","prompt":"Unlock the front door",
         "text":null,"error":null,"created_at":"2026-12-08T10:00:00.123+00:00","finished_at":null,
         "scheduled":false,"cost_usd":0.0042,"pending_confirmations":1,
         "confirmations":[{"id":3,"job_id":"j1","tool":"unlock","class":"sensitive","summary":"unlock (door: front)",
                           "input":"{}","asked_at":"2026-12-08T10:00:01+00:00"}]}
        """
        let job = try JSONDecoder().decode(Job.self, from: Data(json.utf8))
        XCTAssertTrue(job.isRunning)
        XCTAssertNil(job.answer)
        XCTAssertNotNil(job.created)
        XCTAssertEqual(job.confirmations.first?.summary, "unlock (door: front)")
        XCTAssertEqual(Format.cost(job.costUSD), "<1¢")

        let failed = """
        {"job_id":"j2","kind":"research","status":"failed","source":"api","prompt":"p","text":null,
         "error":"boom","created_at":"2026-12-08T10:00:00Z","finished_at":"2026-12-08T10:01:00Z",
         "scheduled":true,"cost_usd":null,"pending_confirmations":0,"confirmations":[]}
        """
        let job2 = try JSONDecoder().decode(Job.self, from: Data(failed.utf8))
        XCTAssertEqual(job2.answer, "Failed: boom")
        XCTAssertNotNil(job2.created)
        XCTAssertFalse(job.canReply, "not scheduled")
    }

    func testWhichJobsTakeReplies() throws {
        func job(_ kind: String, _ status: String, scheduled: Bool) throws -> Job {
            let json = """
            {"job_id":"j","kind":"\(kind)","status":"\(status)","source":"schedule","prompt":"p","text":"t",
             "error":null,"created_at":"2026-12-08T10:00:00Z","finished_at":null,
             "scheduled":\(scheduled),"cost_usd":null,"confirmations":[]}
            """
            return try JSONDecoder().decode(Job.self, from: Data(json.utf8))
        }
        XCTAssertTrue(try job("interactive", "completed", scheduled: true).canReply, "a check-in")
        XCTAssertFalse(try job("interactive", "running", scheduled: true).canReply)
        XCTAssertFalse(try job("interactive", "completed", scheduled: false).canReply)
        let watcher = try job("watch", "completed", scheduled: true)
        XCTAssertFalse(watcher.canReply)
        XCTAssertTrue(watcher.isWatcher && watcher.isResearch)
    }

    func testStepReply() throws {
        let reply = try JSONDecoder().decode(StepReply.self, from: Data(
            #"{"job_id":"j","kind":"interactive","status":"needs_confirmation","text":"I need your OK…","confirmation":{"id":1}}"#.utf8))
        XCTAssertEqual(reply.status, "needs_confirmation")
    }
}

final class ClientTests: XCTestCase {
    func testRequestsCarryTheToken() throws {
        let c = Connection(baseURL: URL(string: "http://10.0.0.184:8100")!, token: "jvs_x")
        let request = try JeevesClient(connection: c).request(
            "GET", "/api/jobs", query: [URLQueryItem(name: "conversation", value: "ios")])
        XCTAssertEqual(request.url?.absoluteString, "http://10.0.0.184:8100/api/jobs?conversation=ios")
        XCTAssertEqual(request.value(forHTTPHeaderField: "Authorization"), "Bearer jvs_x")
        let post = try JeevesClient(connection: c).request("POST", "/api/confirmations/3", body: ["allow": true])
        XCTAssertEqual(post.httpMethod, "POST")
        XCTAssertEqual(try JSONSerialization.jsonObject(with: post.httpBody!) as? [String: Bool], ["allow": true])
    }
}

final class PushTests: XCTestCase {
    func testEnvironmentFromProfile() {
        let dev = "<plist><dict><key>Entitlements</key><dict><key>aps-environment</key>\n\t<string>development</string></dict></dict></plist>"
        XCTAssertEqual(PushEnvironment.fromProfile(dev), "sandbox")
        XCTAssertEqual(PushEnvironment.fromProfile(dev.replacingOccurrences(of: "development", with: "production")), "production")
        XCTAssertEqual(PushEnvironment.fromProfile("<plist/>"), "production")
        XCTAssertEqual(PushEnvironment.hex(Data([0x0a, 0xff])), "0aff")
    }

    func testTargets() {
        let t = PushTarget(userInfo: ["job_id": "j", "confirmation_id": NSNumber(value: 7)])
        XCTAssertEqual(t.jobID, "j")
        XCTAssertEqual(t.confirmationID, 7)
        XCTAssertNil(PushTarget(userInfo: [:]).jobID)
    }
}
