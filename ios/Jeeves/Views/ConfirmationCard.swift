import SwiftUI

/// An action waiting for the user's OK, with Allow and Decline.
struct ConfirmationCard: View {
    @Environment(AppModel.self) private var model
    let confirmation: Confirmation
    /// Called with Jeeves's reply after answering.
    var onAnswered: (StepReply) -> Void = { _ in }
    @State private var busy = false
    @State private var error: String?
    @State private var showInput = false

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            Label("Jeeves needs your OK", systemImage: "hand.raised.fill")
                .font(.subheadline.bold())
                .foregroundStyle(.orange)
            Text("Allow \(confirmation.summary)?")
            DisclosureGroup("Details", isExpanded: $showInput) {
                VStack(alignment: .leading, spacing: 4) {
                    Text("\(confirmation.tool) · \(confirmation.class)").font(.caption).foregroundStyle(.secondary)
                    Text(confirmation.input).font(.caption.monospaced())
                }
                .frame(maxWidth: .infinity, alignment: .leading)
            }
            .font(.callout)
            if let error { Text(error).font(.caption).foregroundStyle(.red) }
            HStack {
                Button("Decline", role: .cancel) { answer(false) }
                    .buttonStyle(.bordered)
                Button("Allow") { answer(true) }
                    .buttonStyle(.borderedProminent)
                if busy { ProgressView().padding(.leading, 6) }
            }
            .disabled(busy)
        }
        .padding()
        .background(.orange.opacity(0.08), in: RoundedRectangle(cornerRadius: 12))
        .overlay(RoundedRectangle(cornerRadius: 12).stroke(.orange.opacity(0.4)))
    }

    private func answer(_ allow: Bool) {
        busy = true
        Task {
            do {
                onAnswered(try await model.answer(confirmation, allow: allow))
                error = nil
            } catch {
                self.error = error.localizedDescription
            }
            busy = false
        }
    }
}
