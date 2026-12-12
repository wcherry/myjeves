import AVFoundation
import SwiftUI

struct SettingsView: View {
    @Environment(AppModel.self) private var model
    @Environment(\.openURL) private var openURL
    @State private var confirmDisconnect = false
    /// `VoiceChoice.identifier`, watched so the row updates after a pick.
    @AppStorage("speechVoice") private var voiceID: String?

    var body: some View {
        NavigationStack {
            Form {
                if let c = model.connection {
                    Section("Server") {
                        if let me = model.me {
                            LabeledContent("Signed in as", value: me.displayName == me.username
                                ? me.username : "\(me.displayName) (\(me.username))")
                        }
                        LabeledContent("Address", value: c.baseURL.absoluteString)
                        LabeledContent("API token", value: "\(c.token.prefix(8))…")
                        Button("Open the dashboard") { openURL(c.baseURL) }
                    }
                }
                Section {
                    LabeledContent("Notifications", value: notificationStatus)
                    if model.notificationsAllowed == false {
                        Button("Open Settings") {
                            if let url = URL(string: UIApplication.openSettingsURLString) { openURL(url) }
                        }
                    }
                    if let error = model.pushError {
                        Text(error).font(.caption).foregroundStyle(.secondary)
                    }
                } header: {
                    Text("Notifications")
                } footer: {
                    Text("Jeeves notifies you when background research or a scheduled job finishes, and when it needs your OK. The server needs an APNs key for this (see the README).")
                }
                Section {
                    NavigationLink {
                        VoiceSettingsView()
                    } label: {
                        LabeledContent("Voice", value: voiceName)
                    }
                } header: {
                    Text("Reading answers aloud")
                } footer: {
                    Text("The voice and speed for answers to the microphone in Ask.")
                }
                Section {
                    Button("Disconnect", role: .destructive) { confirmDisconnect = true }
                } footer: {
                    Text("Removes the token from this iPhone. Revoke it on the dashboard too if the phone is lost.")
                }
                Section {
                    LabeledContent("Version", value: Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "")
                }
            }
            .navigationTitle("Settings")
            .task { await model.loadMe() }
            .confirmationDialog("Disconnect from Jeeves?", isPresented: $confirmDisconnect, titleVisibility: .visible) {
                Button("Disconnect", role: .destructive) { Task { await model.disconnect() } }
            }
        }
    }

    private var voiceName: String {
        voiceID.flatMap(AVSpeechSynthesisVoice.init(identifier:))?.name ?? "Default"
    }

    private var notificationStatus: String {
        switch model.notificationsAllowed {
        case false?: "Off"
        case true? where model.pushRegistered: "On"
        case true?: "Allowed, not registered"
        case nil: "…"
        }
    }
}
