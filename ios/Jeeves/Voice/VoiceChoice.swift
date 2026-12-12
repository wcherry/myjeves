import AVFoundation
import SwiftUI

/// The voice and speed answers are read out with (the Ask tab's
/// microphone), kept on this iPhone. Siri uses its own voice.
enum VoiceChoice {
    private static let voiceKey = "speechVoice"
    private static let rateKey = "speechRate"

    /// The chosen voice's identifier; nil for the system default.
    static var identifier: String? {
        get { UserDefaults.standard.string(forKey: voiceKey) }
        set { UserDefaults.standard.set(newValue, forKey: voiceKey) }
    }

    /// Relative speed: 1 is normal, 0.7 slower, 1.3 faster.
    static var rate: Double {
        get { (UserDefaults.standard.object(forKey: rateKey) as? Double) ?? 1 }
        set { UserDefaults.standard.set(min(max(newValue, 0.7), 1.3), forKey: rateKey) }
    }

    /// The chosen voice if it's still on the phone (a downloaded voice can
    /// be deleted), else the default for the phone's language.
    static var voice: AVSpeechSynthesisVoice? {
        identifier.flatMap(AVSpeechSynthesisVoice.init(identifier:))
            ?? AVSpeechSynthesisVoice(language: AVSpeechSynthesisVoice.currentLanguageCode())
    }

    static func utterance(_ text: String) -> AVSpeechUtterance {
        let u = AVSpeechUtterance(string: text)
        u.voice = voice
        u.rate = utteranceRate(rate)
        return u
    }

    /// Scales the relative speed onto AVSpeech's 0…1 rate, within its limits.
    nonisolated static func utteranceRate(_ relative: Double) -> Float {
        let r = AVSpeechUtteranceDefaultSpeechRate * Float(relative)
        return min(max(r, AVSpeechUtteranceMinimumSpeechRate), AVSpeechUtteranceMaximumSpeechRate)
    }

    /// The voices worth offering: the phone's language (any region), no
    /// novelty voices; Personal Voice first, then the best quality, by name.
    static func available(language: String = AVSpeechSynthesisVoice.currentLanguageCode()) -> [AVSpeechSynthesisVoice] {
        let prefix = language.split(separator: "-").first.map(String.init) ?? language
        return AVSpeechSynthesisVoice.speechVoices()
            .filter { $0.language.hasPrefix(prefix) && !$0.voiceTraits.contains(.isNoveltyVoice) }
            .sorted { order($0) < order($1) }
    }

    private static func order(_ v: AVSpeechSynthesisVoice) -> (Int, String, String) {
        let rank = v.voiceTraits.contains(.isPersonalVoice) ? 0
            : v.quality == .premium ? 1 : v.quality == .enhanced ? 2 : 3
        return (rank, v.name, v.language)
    }

    static func detail(_ v: AVSpeechSynthesisVoice) -> String {
        var parts: [String] = []
        if v.voiceTraits.contains(.isPersonalVoice) { parts.append("Personal Voice") }
        switch v.quality {
        case .premium: parts.append("Premium")
        case .enhanced: parts.append("Enhanced")
        default: break
        }
        parts.append(Locale.current.localizedString(forIdentifier: v.language) ?? v.language)
        return parts.joined(separator: " · ")
    }

    static let sample = "Good evening. The den lights are on, and you have one thing on your calendar tomorrow."
}

/// Settings → Voice: pick a voice, set the speed, and hear it.
struct VoiceSettingsView: View {
    @State private var selected = VoiceChoice.identifier
    @State private var rate = VoiceChoice.rate
    @State private var voices: [AVSpeechSynthesisVoice] = []
    @State private var personal = AVSpeechSynthesizer.personalVoiceAuthorizationStatus
    @State private var preview = AVSpeechSynthesizer()

    var body: some View {
        List {
            Section {
                HStack {
                    Image(systemName: "tortoise").foregroundStyle(.secondary)
                    Slider(value: $rate, in: 0.7...1.3, step: 0.05) { Text("Speed") }
                        .onChange(of: rate) { _, r in VoiceChoice.rate = r }
                    Image(systemName: "hare").foregroundStyle(.secondary)
                }
                .accessibilityElement(children: .contain)
                Button("Preview", systemImage: "play.circle") { play() }
            } header: {
                Text("Speed")
            }

            Section {
                row(title: "System default", detail: "The iPhone's voice for your language", id: nil)
                ForEach(voices, id: \.identifier) { v in
                    row(title: v.name, detail: VoiceChoice.detail(v), id: v.identifier)
                }
            } header: {
                Text("Voice")
            } footer: {
                Text("For more natural voices, download Enhanced or Premium ones in the iPhone's Settings → Accessibility → Read & Speak → Voices, then come back here. Siri answers in Siri's own voice (Settings → Siri).")
            }

            if personal != .authorized {
                Section {
                    switch personal {
                    case .notDetermined:
                        Button("Use my Personal Voice") {
                            Task {
                                personal = await AVSpeechSynthesizer.requestPersonalVoiceAuthorization()
                                load()
                            }
                        }
                    case .denied:
                        Text("Jeeves isn't allowed to use your Personal Voice. Turn it on in Settings → Accessibility → Personal Voice.")
                            .font(.callout).foregroundStyle(.secondary)
                    default:
                        Text("Personal Voice isn't available on this iPhone.")
                            .font(.callout).foregroundStyle(.secondary)
                    }
                } footer: {
                    if personal == .notDetermined {
                        Text("If you've made a Personal Voice (Settings → Accessibility → Personal Voice), Jeeves can answer in it.")
                    }
                }
            }
        }
        .navigationTitle("Voice")
        .onAppear(perform: load)
        .onDisappear { preview.stopSpeaking(at: .immediate) }
    }

    private func row(title: String, detail: String, id: String?) -> some View {
        Button {
            selected = id
            VoiceChoice.identifier = id
            play()
        } label: {
            HStack {
                VStack(alignment: .leading, spacing: 2) {
                    Text(title).foregroundStyle(.primary)
                    Text(detail).font(.caption).foregroundStyle(.secondary)
                }
                Spacer()
                if selected == id { Image(systemName: "checkmark").foregroundStyle(.tint) }
            }
        }
        .accessibilityAddTraits(selected == id ? .isSelected : [])
    }

    private func load() {
        voices = VoiceChoice.available()
        // A chosen voice that has been deleted reads as the default.
        if let id = selected, !voices.contains(where: { $0.identifier == id }) { selected = nil }
    }

    private func play() {
        preview.stopSpeaking(at: .immediate)
        try? AVAudioSession.sharedInstance().setCategory(.playback, mode: .spokenAudio, options: [.duckOthers])
        try? AVAudioSession.sharedInstance().setActive(true)
        preview.speak(VoiceChoice.utterance(VoiceChoice.sample))
    }
}
