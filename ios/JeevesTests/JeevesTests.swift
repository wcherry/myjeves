import AVFoundation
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

final class SiriTests: XCTestCase {
    private func reply(_ status: String, _ text: String, kind: String = "interactive",
                       confirmation: UInt64? = nil) -> StepReply {
        StepReply(jobID: "j", kind: kind, status: status, text: text,
                  confirmation: confirmation.map { StepReply.PendingAction(id: $0) })
    }

    private final class Log: @unchecked Sendable {
        var asked: [String] = []
        var answers: [(UInt64, Bool)] = []
    }

    private func siri(_ first: Result<StepReply, Error>, then next: StepReply? = nil,
                      saysYes: Bool = true, locked: Bool = false, log: Log = Log()) -> SiriAsk {
        SiriAsk(
            ask: { log.asked.append($0); return try first.get() },
            answer: { log.answers.append(($0, $1)); return next! },
            confirm: { _ in saysYes },
            isLocked: { locked })
    }

    func testAnswersAreSpoken() async {
        let log = Log()
        let text = await siri(.success(reply("completed", "The den lights are on.")), log: log).run("  lights on ")
        XCTAssertEqual(text, "The den lights are on.")
        XCTAssertEqual(log.asked, ["lights on"])
        let empty = await siri(.success(reply("completed", "x"))).run("   ")
        XCTAssertEqual(empty, "I didn't catch that.")
    }

    func testActionsNeedAYes() async {
        let ask = reply("needs_confirmation", "I need your OK to unlock the front door. Allow it?", confirmation: 7)
        let log = Log()
        let yes = await siri(.success(ask), then: reply("completed", "Unlocked."), log: log).run("unlock")
        XCTAssertEqual(yes, "Unlocked.")
        XCTAssertEqual(log.answers.map(\.0), [7])
        XCTAssertEqual(log.answers.map(\.1), [true])

        let noLog = Log()
        let no = await siri(.success(ask), then: reply("completed", "OK, I left it locked."),
                            saysYes: false, log: noLog).run("unlock")
        XCTAssertEqual(no, "OK, I left it locked.")
        XCTAssertEqual(noLog.answers.map(\.1), [false])
    }

    func testALockedPhoneDoesNotApprove() async {
        let log = Log()
        let text = await siri(.success(reply("needs_confirmation", "I need your OK to unlock the front door. Allow it?",
                                             confirmation: 7)), locked: true, log: log).run("unlock")
        XCTAssertEqual(text, "I need your OK to unlock the front door. Unlock your iPhone and approve it in Jeeves.")
        XCTAssertTrue(log.answers.isEmpty, "left waiting, not declined")
    }

    func testLongWorkAndProblems() async {
        let research = await siri(.success(reply("running", "Started “x”.", kind: "research"))).run("research x")
        XCTAssertEqual(research, "I've started on that. You'll get a notification when it's ready.")
        let slow = await siri(.failure(APIError.timedOut)).run("hi")
        XCTAssertEqual(slow, "Still working on it. You'll find the answer in the Jeeves app.")
        let away = await siri(.failure(APIError.offline("x"))).run("hi")
        XCTAssertTrue(away.contains("home network"))
        let revoked = await siri(.failure(APIError.unauthorized)).run("hi")
        XCTAssertTrue(revoked.contains("connect it again"))
    }

    func testDecodesTheConfirmation() throws {
        let reply = try JSONDecoder().decode(StepReply.self, from: Data(
            #"{"job_id":"j","kind":"interactive","status":"needs_confirmation","text":"t","confirmation":{"id":4,"tool":"x","class":"confirm","summary":"unlock"}}"#.utf8))
        XCTAssertEqual(reply.confirmation, StepReply.PendingAction(id: 4, summary: "unlock"))
        XCTAssertTrue(reply.needsConfirmation)
    }
}

final class VoiceTests: XCTestCase {
    func testMarkdownIsNotReadOut() {
        XCTAssertEqual(Voice.speakable("**Den lights** are on."), "Den lights are on.")
        XCTAssertEqual(Voice.speakable("## Today\n- Meetup at 6:30\n- *Bring* snacks"), "Today\nMeetup at 6:30\nBring snacks")
        XCTAssertEqual(Voice.speakable("See [the forecast](https://x.example/w) for 5 * 3."), "See the forecast for 5 * 3.")
        XCTAssertEqual(Voice.speakable("Details: https://x.example/a"), "Details:")
    }

    func testWhatIsSaidForAReply() {
        let research = StepReply(jobID: "j", kind: "research", status: "running", text: "Started “x”.")
        XCTAssertEqual(Voice.spoken(research), "I've started on that. You'll get a notification when it's ready.")
        let slow = StepReply(jobID: "j", kind: "interactive", status: "running", text: "Still working…")
        XCTAssertEqual(Voice.spoken(slow), "Still working on it.")
        let ok = StepReply(jobID: "j", kind: "interactive", status: "needs_confirmation",
                           text: "I need your OK to unlock the door. Allow it?",
                           confirmation: StepReply.PendingAction(id: 1))
        XCTAssertEqual(Voice.spoken(ok), "I need your OK to unlock the door. Allow it?")
    }
}

final class VoiceChoiceTests: XCTestCase {
    func testSpeedStaysWithinLimits() {
        XCTAssertEqual(VoiceChoice.utteranceRate(1), AVSpeechUtteranceDefaultSpeechRate)
        XCTAssertLessThanOrEqual(VoiceChoice.utteranceRate(5), AVSpeechUtteranceMaximumSpeechRate)
        XCTAssertGreaterThanOrEqual(VoiceChoice.utteranceRate(0), AVSpeechUtteranceMinimumSpeechRate)
    }

    func testAChosenVoiceIsUsedAndAMissingOneFallsBack() {
        let saved = VoiceChoice.identifier
        defer { VoiceChoice.identifier = saved }
        let voices = VoiceChoice.available(language: "en-US")
        XCTAssertFalse(voices.isEmpty)
        XCTAssertTrue(voices.allSatisfy { $0.language.hasPrefix("en") })
        VoiceChoice.identifier = voices.last!.identifier
        XCTAssertEqual(VoiceChoice.utterance("hi").voice?.identifier, voices.last!.identifier)
        VoiceChoice.identifier = "com.example.deleted-voice"
        XCTAssertNotNil(VoiceChoice.utterance("hi").voice, "falls back to the default")
    }
}
