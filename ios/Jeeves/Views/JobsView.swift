import SwiftUI

/// Every recent job, from any interface (dashboard, Siri, Assist, schedules).
struct JobsView: View {
    @Environment(AppModel.self) private var model
    @State private var jobs: [Job] = []
    @State private var error: String?
    @State private var path: [String] = []

    var body: some View {
        NavigationStack(path: $path) {
            List {
                if let error {
                    Label(error, systemImage: "exclamationmark.triangle").foregroundStyle(.red)
                }
                ForEach(jobs) { job in
                    NavigationLink(value: job.id) { JobRow(job: job) }
                }
            }
            .overlay {
                if jobs.isEmpty && error == nil {
                    ContentUnavailableView("No jobs yet", systemImage: "tray")
                }
            }
            .navigationTitle("Jobs")
            .navigationDestination(for: String.self) { JobDetailView(jobID: $0) }
            .refreshable { await load() }
            .task { await load() }
            .onChange(of: model.openJobID, initial: true) { _, id in
                guard let id else { return }
                path = [id]
                model.openJobID = nil
            }
        }
    }

    private func load() async {
        guard let client = model.client else { return }
        do {
            jobs = try await client.jobs(limit: 50)
            error = nil
        } catch {
            self.error = error.localizedDescription
        }
    }
}

struct JobRow: View {
    let job: Job

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(job.prompt).lineLimit(2)
            HStack(spacing: 6) {
                Text(Format.statusLabel(job.status)).foregroundStyle(Format.statusColor(job.status))
                if !job.confirmations.isEmpty {
                    Text("needs your OK").foregroundStyle(.orange)
                }
                Text("·")
                Text(source)
                Text("·")
                Text(Format.relative(job.created))
                if let cost = Format.cost(job.costUSD) { Text("· \(cost)") }
            }
            .font(.caption)
            .foregroundStyle(.secondary)
        }
        .padding(.vertical, 2)
    }

    private var source: String {
        if job.isWatcher { return "watcher" }
        if job.scheduled { return "scheduled" }
        if job.isResearch { return "research" }
        switch job.source {
        case "voice": return "voice"
        case "web": return "dashboard"
        case "api": return "app / API"
        case "rule": return "home rule"
        default: return job.source
        }
    }
}

/// One job: the question, the answer or report, and anything it waits for.
struct JobDetailView: View {
    @Environment(AppModel.self) private var model
    let jobID: String
    @State private var job: Job?
    @State private var error: String?
    @State private var replyText = ""
    @State private var sending = false
    @State private var replies: [StepReply] = []

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                if let job {
                    Text(job.prompt).font(.headline)
                    HStack(spacing: 6) {
                        Text(Format.statusLabel(job.status)).foregroundStyle(Format.statusColor(job.status))
                        Text("·")
                        Text(Format.relative(job.created))
                        if let cost = Format.cost(job.costUSD) { Text("· \(cost)") }
                    }
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    ForEach(job.confirmations) { c in
                        ConfirmationCard(confirmation: c) { _ in Task { await load() } }
                    }
                    if job.isRunning && job.confirmations.isEmpty {
                        HStack { ProgressView(); Text("Working on it…").foregroundStyle(.secondary) }
                    }
                    if let answer = job.answer {
                        Divider()
                        MarkdownView(markdown: answer)
                    }
                    if job.canReply {
                        replySection
                    }
                } else if let error {
                    Label(error, systemImage: "exclamationmark.triangle").foregroundStyle(.red)
                } else {
                    ProgressView().frame(maxWidth: .infinity)
                }
            }
            .padding()
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .navigationTitle(job?.isResearch == true ? "Report" : "Job")
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            if let text = job?.answer {
                ShareLink(item: text)
            }
        }
        .refreshable { await load() }
        .task {
            await load()
            // Follow a running job until it ends.
            while !Task.isCancelled, job?.isRunning == true {
                try? await Task.sleep(for: .seconds(3))
                await load()
            }
        }
    }

    /// Answers to a check-in ("done", "too easy"); the schedule's next runs
    /// see them.
    @ViewBuilder private var replySection: some View {
        Divider()
        ForEach(replies, id: \.jobID) { r in
            MarkdownView(markdown: r.status == "running" ? "Working on it…" : r.text)
                .padding(10)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(.quaternary.opacity(0.5), in: RoundedRectangle(cornerRadius: 10))
        }
        HStack(alignment: .bottom) {
            TextField("Reply: done, too easy, skip tomorrow…", text: $replyText, axis: .vertical)
                .textFieldStyle(.roundedBorder)
                .lineLimit(1...4)
                .accessibilityIdentifier("replyField")
            Button {
                Task { await sendReply() }
            } label: {
                if sending { ProgressView() } else { Image(systemName: "arrow.up.circle.fill").font(.title2) }
            }
            .disabled(sending || replyText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            .accessibilityLabel("Send reply")
        }
    }

    private func sendReply() async {
        guard let client = model.client else { return }
        let text = replyText.trimmingCharacters(in: .whitespacesAndNewlines)
        sending = true
        defer { sending = false }
        do {
            replies.append(try await client.reply(text, to: jobID))
            replyText = ""
        } catch {
            self.error = error.localizedDescription
        }
    }

    private func load() async {
        guard let client = model.client else { return }
        do {
            job = try await client.job(jobID)
            error = nil
        } catch {
            self.error = error.localizedDescription
        }
    }
}
