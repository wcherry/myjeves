import SwiftUI
import UIKit
import UserNotifications

@main
struct JeevesApp: App {
    @UIApplicationDelegateAdaptor(AppDelegate.self) private var delegate
    @Environment(\.scenePhase) private var scenePhase
    private let model = AppModel.shared

    var body: some Scene {
        WindowGroup {
            RootView()
                .environment(model)
                .onOpenURL { model.handle(link: $0) }
                .onChange(of: scenePhase) { _, phase in
                    if phase == .active { Task { await model.refreshConfirmations() } }
                }
        }
    }
}

final class AppDelegate: NSObject, UIApplicationDelegate, UNUserNotificationCenterDelegate {
    func application(_ application: UIApplication,
                     didFinishLaunchingWithOptions launchOptions: [UIApplication.LaunchOptionsKey: Any]? = nil) -> Bool {
        UNUserNotificationCenter.current().delegate = self
        PushCategory.register()
        Task { @MainActor in
            if AppModel.shared.connection != nil { await AppModel.shared.setUpPush() }
        }
        return true
    }

    func application(_ application: UIApplication, didRegisterForRemoteNotificationsWithDeviceToken deviceToken: Data) {
        Task { @MainActor in await AppModel.shared.didRegister(deviceToken: deviceToken) }
    }

    func application(_ application: UIApplication, didFailToRegisterForRemoteNotificationsWithError error: Error) {
        Task { @MainActor in AppModel.shared.didFailToRegister(error) }
    }

    /// In the foreground: show it anyway, and refresh the approvals badge.
    func userNotificationCenter(_ center: UNUserNotificationCenter, willPresent notification: UNNotification)
        async -> UNNotificationPresentationOptions {
        await AppModel.shared.refreshConfirmations()
        return [.banner, .sound, .list]
    }

    /// A tap, or the Allow / Decline buttons (which may run with the app in
    /// the background, so they use the stored connection directly).
    func userNotificationCenter(_ center: UNUserNotificationCenter, didReceive response: UNNotificationResponse) async {
        let target = PushTarget(userInfo: response.notification.request.content.userInfo)
        switch response.actionIdentifier {
        case PushCategory.allow, PushCategory.decline:
            guard let id = target.confirmationID, let connection = ConnectionStore.load() else { return }
            await Self.answer(id, allow: response.actionIdentifier == PushCategory.allow, connection: connection)
        case PushCategory.replyAction:
            guard let jobID = target.jobID, let connection = ConnectionStore.load(),
                  let text = (response as? UNTextInputNotificationResponse)?.userText,
                  !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            else { return }
            await Self.reply(text, to: jobID, connection: connection)
        default:
            await MainActor.run { AppModel.shared.open(target) }
        }
    }

    /// Sends a reply typed on the notification, then shows Jeeves's answer
    /// in a new notification.
    private static func reply(_ text: String, to jobID: String, connection: Connection) async {
        let content = UNMutableNotificationContent()
        content.sound = nil
        do {
            let reply = try await JeevesClient(connection: connection).reply(text, to: jobID, timeout: 25)
            content.title = "Jeeves"
            content.body = reply.status == "running" ? "Got it. Jeeves is still working on it." : reply.text
            content.userInfo = ["job_id": reply.jobID]
        } catch {
            content.title = "Couldn't send your reply"
            content.body = error.localizedDescription
            content.userInfo = ["job_id": jobID]
        }
        let request = UNNotificationRequest(identifier: "reply-\(jobID)", content: content, trigger: nil)
        try? await UNUserNotificationCenter.current().add(request)
    }

    /// Answers from the notification, then reports the outcome in a new
    /// notification (the app may not be on screen).
    private static func answer(_ id: UInt64, allow: Bool, connection: Connection) async {
        let client = JeevesClient(connection: connection)
        let content = UNMutableNotificationContent()
        content.sound = nil
        do {
            // Background time is short: don't wait for long jobs.
            let reply = try await client.answer(confirmation: id, allow: allow, timeout: 25)
            content.title = allow ? "Allowed" : "Declined"
            content.body = reply.status == "running" ? "Jeeves is still working on it." : reply.text
            content.userInfo = ["job_id": reply.jobID]
        } catch APIError.notFound {
            content.title = "Too late"
            content.body = "That request was already answered or has expired."
        } catch {
            content.title = "Couldn't answer"
            content.body = error.localizedDescription
        }
        let request = UNNotificationRequest(identifier: "answer-\(id)", content: content, trigger: nil)
        try? await UNUserNotificationCenter.current().add(request)
        await AppModel.shared.refreshConfirmations()
    }
}
