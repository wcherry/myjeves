import SwiftUI

/// Everything waiting for the user's OK, from any job.
struct ApprovalsView: View {
    @Environment(AppModel.self) private var model
    @State private var lastReply: StepReply?

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 14) {
                    if let reply = lastReply {
                        VStack(alignment: .leading, spacing: 6) {
                            Text("Jeeves: \(Format.statusLabel(reply.status))").font(.caption.bold()).foregroundStyle(.secondary)
                            MarkdownView(markdown: reply.text)
                        }
                        .padding(12)
                        .background(.thinMaterial, in: RoundedRectangle(cornerRadius: 12))
                    }
                    ForEach(model.confirmations) { c in
                        ConfirmationCard(confirmation: c) { lastReply = $0 }
                    }
                }
                .padding()
            }
            .overlay {
                if model.confirmations.isEmpty && lastReply == nil {
                    ContentUnavailableView(
                        "Nothing to approve", systemImage: "checkmark.shield",
                        description: Text("When Jeeves needs your OK (unlocking a door, deleting an event…), it shows up here and as a notification. Unanswered requests are declined after 10 minutes."))
                }
            }
            .navigationTitle("Approvals")
            .refreshable { await model.refreshConfirmations() }
            .task { await model.refreshConfirmations() }
        }
    }
}
