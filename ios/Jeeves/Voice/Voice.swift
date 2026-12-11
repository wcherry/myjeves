import AVFoundation
import Observation
import Speech

/// The Ask tab's microphone: listens for a question (on the iPhone when it
/// can), sends it when you stop talking, and reads answers out loud.
@MainActor
@Observable
final class Voice: NSObject {
    enum State: Equatable { case idle, listening, speaking }

    private(set) var state: State = .idle
    /// What it has heard so far.
    private(set) var transcript = ""
    /// Why it can't listen (permissions, no recogniser), for the composer.
    private(set) var problem: String?

    /// Sends what was heard after this long without new words.
    static let pause: Duration = .seconds(1.5)
    /// Gives up if nothing is said at all.
    static let silence: Duration = .seconds(8)

    @ObservationIgnored private let recognizer = SFSpeechRecognizer()
    @ObservationIgnored private let engine = AVAudioEngine()
    @ObservationIgnored private var request: SFSpeechAudioBufferRecognitionRequest?
    @ObservationIgnored private var task: SFSpeechRecognitionTask?
    @ObservationIgnored private var timer: Task<Void, Never>?
    @ObservationIgnored private var onHeard: ((String) -> Void)?
    @ObservationIgnored private let synthesizer = AVSpeechSynthesizer()

    override init() {
        super.init()
        synthesizer.delegate = self
    }

    // MARK: - listening

    /// Starts listening; `heard` gets the words once you stop talking
    /// (not if you cancel or say nothing).
    func listen(_ heard: @escaping (String) -> Void) async {
        stopSpeaking()
        problem = nil
        guard state == .idle else { return }
        guard await Self.authorize() else {
            problem = "Allow Microphone and Speech Recognition for Jeeves in Settings."
            return
        }
        guard let recognizer, recognizer.isAvailable else {
            problem = "Speech recognition isn't available right now."
            return
        }
        do {
            let session = AVAudioSession.sharedInstance()
            try session.setCategory(.playAndRecord, mode: .default,
                                    options: [.defaultToSpeaker, .duckOthers, .allowBluetoothA2DP])
            try session.setActive(true, options: .notifyOthersOnDeactivation)

            let request = SFSpeechAudioBufferRecognitionRequest()
            request.shouldReportPartialResults = true
            request.addsPunctuation = true
            // Keep the audio on the phone when the language allows it.
            if recognizer.supportsOnDeviceRecognition { request.requiresOnDeviceRecognition = true }
            let input = engine.inputNode
            input.installTap(onBus: 0, bufferSize: 1024, format: input.outputFormat(forBus: 0)) { buffer, _ in
                request.append(buffer)
            }
            engine.prepare()
            try engine.start()

            self.request = request
            transcript = ""
            onHeard = heard
            state = .listening
            task = recognizer.recognitionTask(with: request) { [weak self] result, error in
                let text = result?.bestTranscription.formattedString
                let ended = (result?.isFinal ?? false) || error != nil
                Task { @MainActor in self?.update(text, ended: ended) }
            }
            restartTimer(Self.silence)
        } catch {
            problem = "Can't use the microphone: \(error.localizedDescription)"
            tearDown()
        }
    }

    /// Stops listening and sends what was heard.
    func finish() {
        guard state == .listening else { return }
        let words = transcript.trimmingCharacters(in: .whitespacesAndNewlines)
        let heard = onHeard
        tearDown()
        if !words.isEmpty { heard?(words) }
    }

    /// Stops listening and drops what was heard.
    func cancel() {
        guard state == .listening else { return }
        tearDown()
    }

    private func update(_ text: String?, ended: Bool) {
        guard state == .listening else { return }
        if let text, !text.isEmpty, text != transcript {
            transcript = text
            restartTimer(Self.pause)
        }
        if ended { finish() }
    }

    private func restartTimer(_ after: Duration) {
        timer?.cancel()
        timer = Task { [weak self] in
            try? await Task.sleep(for: after)
            guard !Task.isCancelled else { return }
            self?.finish()
        }
    }

    private func tearDown() {
        timer?.cancel()
        timer = nil
        if engine.isRunning { engine.stop() }
        engine.inputNode.removeTap(onBus: 0)
        request?.endAudio()
        task?.cancel()
        request = nil
        task = nil
        onHeard = nil
        if state == .listening { state = .idle }
        deactivate()
    }

    private static func authorize() async -> Bool {
        let speech = await withCheckedContinuation { done in
            SFSpeechRecognizer.requestAuthorization { done.resume(returning: $0) }
        }
        guard speech == .authorized else { return false }
        return await AVAudioApplication.requestRecordPermission()
    }

    // MARK: - speaking

    func speak(_ text: String) {
        let words = Self.speakable(text)
        guard !words.isEmpty, state != .listening else { return }
        stopSpeaking()
        let session = AVAudioSession.sharedInstance()
        try? session.setCategory(.playback, mode: .spokenAudio, options: [.duckOthers])
        try? session.setActive(true, options: .notifyOthersOnDeactivation)
        synthesizer.speak(AVSpeechUtterance(string: words))
        state = .speaking
    }

    func stopSpeaking() {
        if synthesizer.isSpeaking { synthesizer.stopSpeaking(at: .immediate) }
        if state == .speaking { state = .idle }
    }

    private func spoke() {
        guard state == .speaking, !synthesizer.isSpeaking else { return }
        state = .idle
        deactivate()
    }

    private func deactivate() {
        try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)
    }

    /// Answers asked for aloud are plain speech already; this drops any
    /// Markdown that slips through so it isn't read out ("asterisk…").
    nonisolated static func speakable(_ text: String) -> String {
        var s = text
        // [label](url) → label; bare links aren't worth reading out.
        s = s.replacingOccurrences(of: #"\[([^\]]+)\]\([^)]*\)"#, with: "$1", options: .regularExpression)
        s = s.replacingOccurrences(of: #"https?://\S+"#, with: "", options: .regularExpression)
        s = s.replacingOccurrences(of: #"(?m)^\s{0,3}(#{1,6}|[-*+]|>)\s+"#, with: "", options: .regularExpression)
        s = s.replacingOccurrences(of: #"\*\*|__|`|~~"#, with: "", options: .regularExpression)
        s = s.replacingOccurrences(of: #"(?<![\w*])\*(?!\s)|(?<!\s)\*(?![\w*])"#, with: "", options: .regularExpression)
        return s.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    /// What to say for the reply to a spoken question.
    nonisolated static func spoken(_ reply: StepReply) -> String {
        if reply.status == "running" {
            return reply.kind == "interactive"
                ? "Still working on it."
                : "I've started on that. You'll get a notification when it's ready."
        }
        // An action waiting for an OK: "I need your OK to …. Allow it?",
        // answered on the card in the chat.
        return reply.text
    }
}

extension Voice: AVSpeechSynthesizerDelegate {
    nonisolated func speechSynthesizer(_ synthesizer: AVSpeechSynthesizer, didFinish utterance: AVSpeechUtterance) {
        Task { @MainActor in self.spoke() }
    }

    nonisolated func speechSynthesizer(_ synthesizer: AVSpeechSynthesizer, didCancel utterance: AVSpeechUtterance) {
        Task { @MainActor in self.spoke() }
    }
}
