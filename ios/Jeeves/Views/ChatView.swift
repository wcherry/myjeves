import Observation
import SwiftUI

/// The "Ask" conversation (stored on the server as `api:ios`).
@MainActor
@Observable
final class ChatModel {
    /// Oldest first.
    private(set) var jobs: [Job] = []
    /// A question sent but not yet recorded as a job.
    private(set) var sending: String?
    private(set) var error: String?
    private(set) var loaded = false
    private var polling: Task<Void, Never>?

    func load(_ client: JeevesClient) async {
        do {
            jobs = try await client.jobs(limit: 30, conversation: JeevesClient.conversation, full: true).reversed()
            error = nil
            loaded = true
            pollIfNeeded(client)
        } catch {
            self.error = error.localizedDescription
        }
    }

    func send(_ prompt: String, client: JeevesClient) async {
        sending = prompt
        error = nil
        do {
            let reply = try await client.ask(prompt)
            sending = nil
            await refresh(reply.jobID, client: client)
        } catch {
            sending = nil
            self.error = error.localizedDescription
        }
        pollIfNeeded(client)
    }

    /// Re-reads one job (after a reply, or while it runs).
    func refresh(_ id: String, client: JeevesClient) async {
        guard let job = try? await client.job(id) else { return }
        if let i = jobs.firstIndex(where: { $0.id == id }) { jobs[i] = job } else { jobs.append(job) }
    }

    /// Watches running jobs every two seconds until they finish.
    func pollIfNeeded(_ client: JeevesClient) {
        guard polling == nil, jobs.contains(where: \.isRunning) else { return }
        polling = Task { [weak self] in
            while let self, !Task.isCancelled {
                try? await Task.sleep(for: .seconds(2))
                let running = self.jobs.filter(\.isRunning).map(\.id)
                if running.isEmpty { break }
                for id in running { await self.refresh(id, client: client) }
            }
            self?.polling = nil
        }
    }

    func stop() {
        polling?.cancel()
        polling = nil
    }
}

struct ChatView: View {
    @Environment(AppModel.self) private var model
    @State private var chat = ChatModel()
    @State private var draft = ""
    /// Replaced after each send: a fresh text field. Clearing the old one
    /// isn't enough, because the keyboard puts back a pending autocorrect
    /// or predictive suggestion after the text is set to "".
    @State private var composerID = UUID()
    @FocusState private var focused: Bool

    var body: some View {
        NavigationStack {
            ScrollViewReader { proxy in
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 16) {
                        if chat.loaded && chat.jobs.isEmpty && chat.sending == nil {
                            ContentUnavailableView(
                                "Ask Jeeves", systemImage: "sparkles",
                                description: Text("Questions, your calendar and tasks, the house… Longer research runs in the background and you get a notification when it's done."))
                                .padding(.top, 60)
                        }
                        ForEach(chat.jobs) { job in
                            ExchangeView(job: job) {
                                guard let client = model.client else { return }
                                Task {
                                    await chat.refresh(job.id, client: client)
                                    chat.pollIfNeeded(client)
                                }
                            }
                            .id(job.id)
                        }
                        if let sending = chat.sending {
                            Bubble(text: sending, mine: true)
                            HStack(spacing: 8) {
                                ProgressView()
                                Text("Thinking…").foregroundStyle(.secondary)
                            }
                            .id("sending")
                        }
                        if let error = chat.error {
                            Label(error, systemImage: "exclamationmark.triangle")
                                .font(.callout).foregroundStyle(.red)
                        }
                    }
                    .padding()
                }
                .scrollDismissesKeyboard(.interactively)
                .onChange(of: chat.jobs.last?.id) { _, id in
                    withAnimation { proxy.scrollTo(id, anchor: .bottom) }
                }
                .onChange(of: chat.sending) { _, s in
                    if s != nil { withAnimation { proxy.scrollTo("sending", anchor: .bottom) } }
                }
            }
            .safeAreaInset(edge: .bottom) { composer }
            .navigationDestination(for: String.self) { JobDetailView(jobID: $0) }
            .navigationTitle("Jeeves")
            .navigationBarTitleDisplayMode(.inline)
            .refreshable { if let client = model.client { await chat.load(client) } }
            .task { if let client = model.client { await chat.load(client) } }
            .onDisappear { chat.stop() }
        }
    }

    private var composer: some View {
        HStack(alignment: .bottom, spacing: 8) {
            TextField("Ask Jeeves…", text: $draft, axis: .vertical)
                .lineLimit(1...5)
                .focused($focused)
                .accessibilityIdentifier("ask")
                .id(composerID)
                .padding(.horizontal, 12)
                .padding(.vertical, 8)
                .background(.background, in: RoundedRectangle(cornerRadius: 18))
                .overlay(RoundedRectangle(cornerRadius: 18).stroke(.quaternary))
            Button {
                let prompt = draft.trimmingCharacters(in: .whitespacesAndNewlines)
                guard !prompt.isEmpty, let client = model.client else { return }
                draft = ""
                composerID = UUID()
                Task {
                    // Keep the keyboard up on the new field.
                    focused = true
                    await chat.send(prompt, client: client)
                }
            } label: {
                Image(systemName: "arrow.up.circle.fill").font(.system(size: 30))
            }
            .disabled(draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || chat.sending != nil)
            .accessibilityLabel("Send")
        }
        .padding(.horizontal)
        .padding(.vertical, 8)
        .background(.bar)
    }
}

/// One question and its answer.
struct ExchangeView: View {
    let job: Job
    var onChange: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Bubble(text: job.prompt, mine: true)
            ForEach(job.confirmations) { c in
                ConfirmationCard(confirmation: c) { _ in onChange() }
            }
            if job.isRunning && job.confirmations.isEmpty {
                HStack(spacing: 8) {
                    ProgressView()
                    Text(job.isResearch ? "Researching in the background…" : "Working…")
                        .foregroundStyle(.secondary)
                }
            } else if let answer = job.answer {
                VStack(alignment: .leading, spacing: 6) {
                    if job.isResearch {
                        NavigationLink(value: job.id) {
                            Label("Research report", systemImage: "doc.text.magnifyingglass").font(.caption.bold())
                        }
                    }
                    MarkdownView(markdown: answer)
                        .foregroundStyle(job.status == "failed" ? .red : .primary)
                }
                .padding(12)
                .background(.thinMaterial, in: RoundedRectangle(cornerRadius: 14))
            }
        }
    }
}

struct Bubble: View {
    let text: String
    let mine: Bool

    var body: some View {
        HStack {
            if mine { Spacer(minLength: 40) }
            Text(text)
                .padding(.horizontal, 12)
                .padding(.vertical, 8)
                .background(mine ? Color.accentColor : Color.secondary.opacity(0.15),
                            in: RoundedRectangle(cornerRadius: 16))
                .foregroundStyle(mine ? .white : .primary)
                .textSelection(.enabled)
            if !mine { Spacer(minLength: 40) }
        }
    }
}
