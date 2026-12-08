import SwiftUI

/// First launch: connect to the Jeeves server.
struct ConnectView: View {
    @Environment(AppModel.self) private var model
    @State private var url = ""
    @State private var token = ""
    @State private var error: String?
    @State private var busy = false

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    VStack(alignment: .leading, spacing: 8) {
                        Label("Scan to connect", systemImage: "qrcode.viewfinder").font(.headline)
                        Text("On the Jeeves dashboard, open **API tokens** and create a token for this iPhone. Scan the QR code it shows with the **Camera** app.")
                            .font(.callout)
                            .foregroundStyle(.secondary)
                    }
                    .padding(.vertical, 4)
                }
                Section("Or enter it by hand") {
                    TextField(text: $url, prompt: Text(verbatim: "Server, e.g. http://10.0.0.184:8100")) { Text("Server") }
                        .accessibilityIdentifier("server")
                        .keyboardType(.URL)
                        .textContentType(.URL)
                        .autocorrectionDisabled()
                        .textInputAutocapitalization(.never)
                    SecureField("API token (jvs_…)", text: $token)
                        .accessibilityIdentifier("token")
                        .autocorrectionDisabled()
                        .textInputAutocapitalization(.never)
                }
                if let error {
                    Section { Text(error).foregroundStyle(.red) }
                }
                Section {
                    Button {
                        Task { await connect() }
                    } label: {
                        HStack {
                            Text("Connect")
                            if busy { Spacer(); ProgressView() }
                        }
                    }
                    .disabled(busy || url.isEmpty || token.isEmpty)
                }
            }
            .navigationTitle("Jeeves")
        }
    }

    private func connect() async {
        busy = true
        defer { busy = false }
        switch Connection.make(url: url, token: token) {
        case .failure(let e):
            error = e.localizedDescription
        case .success(let connection):
            do {
                try await model.connect(connection)
                error = nil
            } catch {
                self.error = error.localizedDescription
            }
        }
    }
}
