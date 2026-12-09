import Foundation
import UserNotifications

/// Notification categories the server uses (`jeeves-push`), with buttons.
enum PushCategory {
    static let confirm = "JEEVES_CONFIRM"
    static let job = "JEEVES_JOB"
    /// A scheduled check-in: a Reply button with a text field.
    static let reply = "JEEVES_REPLY"
    static let replyAction = "REPLY"
    static let allow = "ALLOW"
    static let decline = "DECLINE"

    static func register() {
        // Allowing runs an action (unlock, delete…): only after Face ID / the
        // passcode. Declining is always safe.
        let allow = UNNotificationAction(identifier: allow, title: "Allow", options: [.authenticationRequired])
        let decline = UNNotificationAction(identifier: decline, title: "Decline", options: [])
        let confirm = UNNotificationCategory(identifier: confirm, actions: [allow, decline], intentIdentifiers: [])
        let job = UNNotificationCategory(identifier: job, actions: [], intentIdentifiers: [])
        let replyAction = UNTextInputNotificationAction(
            identifier: replyAction, title: "Reply", options: [],
            textInputButtonTitle: "Send", textInputPlaceholder: "Done, too easy, skip tomorrow…")
        let reply = UNNotificationCategory(identifier: reply, actions: [replyAction], intentIdentifiers: [])
        UNUserNotificationCenter.current().setNotificationCategories([confirm, job, reply])
    }
}

/// What a notification refers to.
struct PushTarget: Equatable {
    let jobID: String?
    let confirmationID: UInt64?

    init(userInfo: [AnyHashable: Any]) {
        jobID = userInfo["job_id"] as? String
        confirmationID = (userInfo["confirmation_id"] as? NSNumber)?.uint64Value
    }
}

enum PushEnvironment {
    /// Which APNs environment this build's device token belongs to. Builds
    /// run from Xcode are signed for development (sandbox); TestFlight and
    /// App Store builds for production. The provisioning profile says which.
    static var current: String {
        #if targetEnvironment(simulator)
        return "sandbox"
        #else
        guard let url = Bundle.main.url(forResource: "embedded", withExtension: "mobileprovision"),
              let data = try? Data(contentsOf: url),
              let text = String(data: data, encoding: .isoLatin1)
        else { return "production" } // App Store builds carry no profile.
        return fromProfile(text)
        #endif
    }

    static func fromProfile(_ text: String) -> String {
        guard let key = text.range(of: "<key>aps-environment</key>"),
              let open = text.range(of: "<string>", range: key.upperBound..<text.endIndex),
              let close = text.range(of: "</string>", range: open.upperBound..<text.endIndex)
        else { return "production" }
        return text[open.upperBound..<close.lowerBound] == "development" ? "sandbox" : "production"
    }

    static func hex(_ token: Data) -> String {
        token.map { String(format: "%02x", $0) }.joined()
    }
}
