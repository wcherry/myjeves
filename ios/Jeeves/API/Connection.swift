import Foundation
import Security

/// Where the Jeeves server is and the API token to use.
struct Connection: Equatable {
    var baseURL: URL
    var token: String

    static let tokenPrefix = "jvs_"

    /// Validates what the user typed (or the QR code carried).
    static func make(url: String, token: String) -> Result<Connection, ConnectionError> {
        var text = url.trimmingCharacters(in: .whitespacesAndNewlines)
        if !text.contains("://") { text = "http://" + text }
        while text.hasSuffix("/") { text.removeLast() }
        guard let parsed = URL(string: text),
              let scheme = parsed.scheme?.lowercased(), scheme == "http" || scheme == "https",
              parsed.host?.isEmpty == false,
              parsed.query == nil
        else { return .failure(.badURL) }
        let token = token.trimmingCharacters(in: .whitespacesAndNewlines)
        guard token.hasPrefix(tokenPrefix), token.count > tokenPrefix.count + 16 else {
            return .failure(.badToken)
        }
        return .success(Connection(baseURL: parsed, token: token))
    }

    /// `jeeves://connect?url=…&token=…`, from the dashboard's QR code.
    static func fromLink(_ url: URL) -> Result<Connection, ConnectionError>? {
        guard url.scheme == "jeeves", url.host == "connect",
              let items = URLComponents(url: url, resolvingAgainstBaseURL: false)?.queryItems
        else { return nil }
        let value = { (name: String) in items.first { $0.name == name }?.value ?? "" }
        return make(url: value("url"), token: value("token"))
    }
}

enum ConnectionError: Error, Equatable, LocalizedError {
    case badURL, badToken

    var errorDescription: String? {
        switch self {
        case .badURL: "Enter the server address, like http://10.0.0.184:8100."
        case .badToken: "Enter an API token from the dashboard (it starts with jvs_)."
        }
    }
}

/// The connection is kept in the Keychain (token) and UserDefaults (URL).
enum ConnectionStore {
    private static let service = "dev.williamcherry.jeeves"
    private static let account = "api-token"
    private static let urlKey = "serverURL"

    static func load() -> Connection? {
        guard let text = UserDefaults.standard.string(forKey: urlKey),
              let url = URL(string: text),
              let token = readToken()
        else { return nil }
        return Connection(baseURL: url, token: token)
    }

    static func save(_ connection: Connection) {
        UserDefaults.standard.set(connection.baseURL.absoluteString, forKey: urlKey)
        deleteToken()
        let item: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
            // Readable while locked after the first unlock: notification
            // actions (Allow / Decline) need it.
            kSecAttrAccessible as String: kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly,
            kSecValueData as String: Data(connection.token.utf8),
        ]
        SecItemAdd(item as CFDictionary, nil)
    }

    static func clear() {
        UserDefaults.standard.removeObject(forKey: urlKey)
        deleteToken()
    }

    private static func readToken() -> String? {
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
            kSecReturnData as String: true,
            kSecMatchLimit as String: kSecMatchLimitOne,
        ]
        var result: AnyObject?
        guard SecItemCopyMatching(query as CFDictionary, &result) == errSecSuccess,
              let data = result as? Data
        else { return nil }
        return String(data: data, encoding: .utf8)
    }

    private static func deleteToken() {
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
        ]
        SecItemDelete(query as CFDictionary)
    }
}
