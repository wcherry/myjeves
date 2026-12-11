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
    /// Reads answers out (the microphone's questions).
    var speak: ((String) -> Void)?
    /// A question asked aloud whose answer is still to be read out.
    private var speakWhenDone: String?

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

    /// `aloud`: asked by voice, so the answer is read out, now or when the
    /// job finishes (after a slow answer, or an Allow on its card).
    func send(_ prompt: String, client: JeevesClient, aloud: Bool = false) async {
        sending = prompt
        error = nil
        do {
            let reply = try await client.ask(prompt, voice: aloud)
            sending = nil
            if aloud {
                speak?(Voice.spoken(reply))
                let waiting = reply.needsConfirmation || (reply.status == "running" && reply.kind == "interactive")
                speakWhenDone = waiting ? reply.jobID : nil
            }
            await refresh(reply.jobID, client: client)
        } catch {
            sending = nil
            self.error = error.localizedDescription
            if aloud { speak?(error.localizedDescription) }
        }
        pollIfNeeded(client)
    }

    /// Re-reads one job (after a reply, or while it runs).
    func refresh(_ id: String, client: JeevesClient) async {
        guard let job = try? await client.job(id) else { return }
        if let i = jobs.firstIndex(where: { $0.id == id }) { jobs[i] = job } else { jobs.append(job) }
        if id == speakWhenDone, !job.isRunning {
            speakWhenDone = nil
            speak?(job.answer ?? "Done.")
        }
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
    @State private var voice = Voice()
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
            .task {
                let voice = voice
                chat.speak = { voice.speak($0) }
                if let client = model.client { await chat.load(client) }
            }
            .onDisappear {
                chat.stop()
                voice.cancel()
                voice.stopSpeaking()
            }
        }
    }

    private var composer: some View {
        VStack(alignment: .leading, spacing: 6) {
            if let problem = voice.problem {
                Label(problem, systemImage: "mic.slash")
                    .font(.caption).foregroundStyle(.red)
            }
            HStack(alignment: .bottom, spacing: 8) {
                if voice.state == .listening {
                    listening
                } else {
                    TextField("Ask Jeeves…", text: $draft, axis: .vertical)
                        .lineLimit(1...5)
                        .focused($focused)
                        .accessibilityIdentifier("ask")
                        .id(composerID)
                        .padding(.horizontal, 12)
                        .padding(.vertical, 8)
                        .background(.background, in: RoundedRectangle(cornerRadius: 18))
                        .overlay(RoundedRectangle(cornerRadius: 18).stroke(.quaternary))
                    trailingButton
                }
            }
        }
        .padding(.horizontal)
        .padding(.vertical, 8)
        .background(.bar)
    }

    private var trimmedDraft: String { draft.trimmingCharacters(in: .whitespacesAndNewlines) }

    /// Send when something is typed; otherwise the microphone, or stop
    /// while an answer is being read out.
    @ViewBuilder private var trailingButton: some View {
        if !trimmedDraft.isEmpty {
            Button {
                let prompt = trimmedDraft
                guard let client = model.client else { return }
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
            .disabled(chat.sending != nil)
            .accessibilityLabel("Send")
        } else if voice.state == .speaking {
            Button { voice.stopSpeaking() } label: {
                Image(systemName: "speaker.slash.circle.fill").font(.system(size: 30))
            }
            .accessibilityLabel("Stop reading")
        } else {
            Button {
                focused = false
                Task {
                    await voice.listen { words in
                        guard let client = model.client else { return }
                        Task { await chat.send(words, client: client, aloud: true) }
                    }
                }
            } label: {
                Image(systemName: "mic.circle.fill").font(.system(size: 30))
            }
            .disabled(chat.sending != nil || model.client == nil)
            .accessibilityLabel("Ask out loud")
            .accessibilityIdentifier("mic")
        }
    }

    /// While listening: the words so far, cancel, and send now.
    private var listening: some View {
        HStack(alignment: .bottom, spacing: 8) {
            Button { voice.cancel() } label: {
                Image(systemName: "xmark.circle.fill").font(.system(size: 30)).foregroundStyle(.secondary)
            }
            .accessibilityLabel("Cancel")
            HStack(spacing: 8) {
                Image(systemName: "waveform")
                    .foregroundStyle(.red)
                    .symbolEffect(.variableColor.iterative, options: .repeating)
                Text(voice.transcript.isEmpty ? "Listening…" : voice.transcript)
                    .foregroundStyle(voice.transcript.isEmpty ? .secondary : .primary)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 8)
            .background(.background, in: RoundedRectangle(cornerRadius: 18))
            .overlay(RoundedRectangle(cornerRadius: 18).stroke(.red.opacity(0.6)))
            Button { voice.finish() } label: {
                Image(systemName: "arrow.up.circle.fill").font(.system(size: 30))
            }
            .disabled(voice.transcript.isEmpty)
            .accessibilityLabel("Send now")
        }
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
