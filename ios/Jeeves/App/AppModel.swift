import Foundation
import Observation
import UIKit
import UserNotifications

enum Tab: Hashable {
    case chat, jobs, approvals, settings
}

/// App-wide state: the connection, pending confirmations, push status and
/// where a tapped notification should lead.
@MainActor
@Observable
final class AppModel {
    static let shared = AppModel()

    private(set) var connection: Connection? = ConnectionStore.load()
    var tab: Tab = .chat
    /// A job to open (from a notification).
    var openJobID: String?
    /// A `jeeves://connect` link waiting for the user's OK.
    var pendingLink: Connection?
    var linkError: String?

    private(set) var confirmations: [Confirmation] = []
    /// Who the token acts for (servers before accounts don't say).
    private(set) var me: Me?
    private(set) var notificationsAllowed: Bool?
    private(set) var pushRegistered = false
    private(set) var pushError: String?
    private var deviceToken: String?

    var client: JeevesClient? { connection.map { JeevesClient(connection: $0) } }

    // MARK: - connection

    /// Checks the server and token, then keeps them.
    func connect(_ connection: Connection) async throws {
        _ = try await JeevesClient(connection: connection).confirmations()
        if let old = self.connection, old != connection { await forgetDevice() }
        ConnectionStore.save(connection)
        self.connection = connection
        me = nil
        pendingLink = nil
        tab = .chat
        await setUpPush()
    }

    func disconnect() async {
        await forgetDevice()
        ConnectionStore.clear()
        connection = nil
        me = nil
        confirmations = []
        pushRegistered = false
        try? await UNUserNotificationCenter.current().setBadgeCount(0)
    }

    func loadMe() async {
        guard let client else { return }
        me = try? await client.me()
    }

    func handle(link url: URL) {
        switch Connection.fromLink(url) {
        case .success(let c)?: pendingLink = c
        case .failure(let e)?: linkError = e.localizedDescription
        case nil: break
        }
    }

    // MARK: - confirmations

    func refreshConfirmations() async {
        guard let client else { return }
        if let list = try? await client.confirmations() {
            confirmations = list
            try? await UNUserNotificationCenter.current().setBadgeCount(list.count)
        }
    }

    /// Answers a confirmation and returns what Jeeves said next.
    func answer(_ confirmation: Confirmation, allow: Bool) async throws -> StepReply {
        guard let client else { throw APIError.unauthorized }
        confirmations.removeAll { $0.id == confirmation.id }
        defer { Task { await refreshConfirmations() } }
        return try await client.answer(confirmation: confirmation.id, allow: allow)
    }

    // MARK: - push

    func setUpPush() async {
        PushCategory.register()
        let center = UNUserNotificationCenter.current()
        let allowed = (try? await center.requestAuthorization(options: [.alert, .sound, .badge])) ?? false
        notificationsAllowed = allowed
        if allowed { UIApplication.shared.registerForRemoteNotifications() }
    }

    func didRegister(deviceToken data: Data) async {
        let token = PushEnvironment.hex(data)
        deviceToken = token
        guard let client else { return }
        do {
            try await client.registerDevice(
                apnsToken: token, name: UIDevice.current.name, environment: PushEnvironment.current)
            pushRegistered = true
            pushError = nil
        } catch {
            pushRegistered = false
            pushError = error.localizedDescription
        }
    }

    func didFailToRegister(_ error: Error) {
        pushRegistered = false
        pushError = error.localizedDescription
    }

    private func forgetDevice() async {
        guard let token = deviceToken, let client else { return }
        try? await client.forgetDevice(apnsToken: token)
    }

    /// A notification was tapped: go to what it is about.
    func open(_ target: PushTarget) {
        if target.confirmationID != nil {
            tab = .approvals
        } else if let job = target.jobID {
            tab = .jobs
            openJobID = job
        }
        Task { await refreshConfirmations() }
    }
}
