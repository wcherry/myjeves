import SwiftUI

struct RootView: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        @Bindable var model = model
        Group {
            if model.connection == nil {
                ConnectView()
            } else {
                TabView(selection: $model.tab) {
                    ChatView()
                        .tabItem { Label("Ask", systemImage: "bubble.left.and.bubble.right") }
                        .tag(Tab.chat)
                    JobsView()
                        .tabItem { Label("Jobs", systemImage: "list.bullet.rectangle") }
                        .tag(Tab.jobs)
                    ApprovalsView()
                        .tabItem { Label("Approvals", systemImage: "checkmark.shield") }
                        .badge(model.confirmations.count)
                        .tag(Tab.approvals)
                    SettingsView()
                        .tabItem { Label("Settings", systemImage: "gear") }
                        .tag(Tab.settings)
                }
            }
        }
        .sheet(item: $model.pendingLinkItem) { item in
            LinkConfirmView(connection: item.connection)
        }
        .alert("Can't use that link", isPresented: .constant(model.linkError != nil)) {
            Button("OK") { model.linkError = nil }
        } message: {
            Text(model.linkError ?? "")
        }
    }
}

/// Asks before connecting to a server from a scanned QR code.
struct LinkConfirmView: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    let connection: Connection
    @State private var error: String?
    @State private var busy = false

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    LabeledContent("Server", value: connection.baseURL.absoluteString)
                    LabeledContent("Token", value: "\(connection.token.prefix(8))…")
                } footer: {
                    Text("Only connect to your own Jeeves server.")
                }
                if let error { Section { Text(error).foregroundStyle(.red) } }
            }
            .navigationTitle("Connect to Jeeves?")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { model.pendingLink = nil; dismiss() }
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Connect") {
                        busy = true
                        Task {
                            do { try await model.connect(connection); dismiss() } catch {
                                self.error = error.localizedDescription
                            }
                            busy = false
                        }
                    }
                    .disabled(busy)
                }
            }
        }
        .presentationDetents([.medium])
    }
}

struct LinkItem: Identifiable {
    let connection: Connection
    var id: String { connection.baseURL.absoluteString + connection.token }
}

extension AppModel {
    var pendingLinkItem: LinkItem? {
        get { pendingLink.map(LinkItem.init) }
        set { pendingLink = newValue?.connection }
    }
}

enum Format {
    static func relative(_ date: Date?) -> String {
        guard let date else { return "" }
        let f = RelativeDateTimeFormatter()
        f.unitsStyle = .short
        return f.localizedString(for: date, relativeTo: .now)
    }

    static func cost(_ usd: Double?) -> String? {
        guard let usd, usd > 0 else { return nil }
        return usd < 0.01 ? "<1¢" : String(format: "$%.2f", usd)
    }

    static func statusLabel(_ status: String) -> String {
        switch status {
        case "completed": "Done"
        case "running": "Working…"
        case "failed": "Failed"
        case "refused": "Declined"
        default: status.capitalized
        }
    }

    static func statusColor(_ status: String) -> Color {
        switch status {
        case "completed": .green
        case "running": .blue
        case "failed", "refused": .red
        default: .secondary
        }
    }
}
