import LuviaShared
import SwiftUI
import UIKit

/// Personal Tailscale SSH login and a host-created `luvia3:` invite.
/// Uses AppModel only. Does not open a check URL, send a role, or log a device key.
struct PairingView: View {
    @Bindable var model: AppModel
    var onPaired: () -> Void
    var onClose: (() -> Void)?

    @State private var requested = PairStage.choose
    @State private var address = ""
    @State private var port = ""
    @State private var observed: ObservedAccountHost?
    @State private var loginError: String?
    @State private var loginBusy = false
    @State private var deviceName = PairingIdentity.deviceLabel
    @State private var draft: InviteDraft?
    @State private var inviteURI = ""
    @State private var inviteError: String?
    @State private var inviteBusy = false
    @State private var scanning = false
    @State private var loginEpoch = 0
    @State private var inviteEpoch = 0
    @State private var loginTask: _Concurrency.Task<Void, Never>?
    @State private var inviteTask: _Concurrency.Task<Void, Never>?
    @State private var finished = false
    @FocusState private var focus: PairFocus?

    private var stage: PairStage {
        if draft != nil || inviteBusy { return .invite }
        if observed != nil || loginBusy { return .login }
        return requested
    }

    var body: some View {
        NavigationStack {
            stageBody
                .toolbar(.hidden, for: .navigationBar)
                .toolbar {
                    ToolbarItemGroup(placement: .keyboard) {
                        Spacer()
                        Button("完成") { dismissKeyboard() }
                    }
                }
        }
        .preferredColorScheme(.dark)
        .onDisappear {
            if !finished && !scanning {
                abandonLogin()
                abandonInvite()
            }
        }
        .sheet(isPresented: $scanning) {
            QRScannerView(
                onCode: { code in
                    let raw = code
                    inviteURI = raw
                    scanning = false
                    redeem(raw)
                },
                onUnavailable: {
                    inviteError = "相机不可用。"
                    scanning = false
                },
                onDenied: {
                    inviteError = "相机被拒绝。可以到系统设置打开，或粘贴 luvia3:。"
                    scanning = false
                },
                onCancel: { scanning = false }
            )
        }
    }

    @ViewBuilder
    private var stageBody: some View {
        ZStack(alignment: .top) {
            PairColor.stage.ignoresSafeArea()
            ScrollView {
                VStack(alignment: .leading, spacing: 16) {
                    switch stage {
                    case .choose:
                        choose
                    case .login:
                        login
                    case .invite:
                        invite
                    }
                }
                .padding(.horizontal, 20)
                .padding(.top, 72)
                .padding(.bottom, 32)
            }
            chrome
        }
    }

    private var choose: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("怎么连上这台电脑")
                .font(.system(size: 28, weight: .bold))
                .foregroundStyle(.white)
            Text("个人登录用你的 Unix 用户走 Tailscale SSH。扫描邀请则用电脑上的 luvia3: 码，角色由电脑确认。")
                .font(.system(size: 15))
                .foregroundStyle(PairColor.label2)
            Button(action: { requested = .login }) {
                Text("个人登录")
                    .frame(maxWidth: .infinity)
            }
            .buttonStyle(.borderedProminent)
            .tint(PairColor.blue)
            Text("填地址、端口和用户名。先看 Tailscale SSH 出示的整段指纹，接受之后才会保存并连接。端口留空就是 22。")
                .font(.system(size: 13))
                .foregroundStyle(PairColor.label2)
            Button(action: { requested = .invite }) {
                Text("扫描邀请")
                    .frame(maxWidth: .infinity)
            }
            .buttonStyle(.bordered)
            .tint(.white)
            Text("在电脑终端运行 luvia-host pair --role …（不要 --key）。扫它显示的 luvia3: 码，再在电脑上确认指纹和角色。")
                .font(.system(size: 13))
                .foregroundStyle(PairColor.label2)
        }
    }

    private var login: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("个人登录")
                .font(.system(size: 28, weight: .bold))
                .foregroundStyle(.white)
            if let observed {
                Text("\(observed.username)@\(observed.address):\(observed.port)。这是 Tailscale SSH 出示的指纹，多半不是 /etc/ssh 里的系统密钥。接受整段之后才会保存。若要批准，会打开 Tailscale 登录页。")
                    .font(.system(size: 15))
                    .foregroundStyle(PairColor.label2)
                Text("这台电脑的 SSH 指纹")
                    .font(.system(size: 15, weight: .semibold))
                    .foregroundStyle(.white)
                Text(observed.fingerprint)
                    .font(.system(size: 15, design: .monospaced))
                    .foregroundStyle(.white)
                    .textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)
                Button(action: accept) {
                    if loginBusy {
                        ProgressView().tint(.white)
                    } else {
                        Text("这是这台电脑").frame(maxWidth: .infinity)
                    }
                }
                .buttonStyle(.borderedProminent)
                .tint(PairColor.blue)
                .disabled(loginBusy)
                Button("不是这台电脑", action: abandonLogin)
                    .buttonStyle(.bordered)
                    .tint(.white)
            } else {
                field("用户@主机", text: $address, prompt: "misaka@mac-mini", focus: .address)
                field("SSH 端口", text: $port, prompt: "留空为 22", focus: .port)
                    .keyboardType(.numberPad)
                Button(action: observe) {
                    if loginBusy {
                        ProgressView().tint(.white)
                    } else {
                        Text("读取指纹").frame(maxWidth: .infinity)
                    }
                }
                .buttonStyle(.borderedProminent)
                .tint(PairColor.blue)
                .disabled(loginBusy)
            }
            if let loginError {
                Text(loginError)
                    .font(.system(size: 13))
                    .foregroundStyle(Color(hex: "FF3B30"))
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
        }
    }

    private var invite: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("扫描邀请")
                .font(.system(size: 28, weight: .bold))
                .foregroundStyle(.white)
            if let draft {
                Text("电脑上会显示名称、指纹和角色。核对后，在电脑上输入 yes 授权。")
                    .font(.system(size: 15))
                    .foregroundStyle(PairColor.label2)
                Text("设备密钥指纹")
                    .font(.system(size: 15, weight: .semibold))
                    .foregroundStyle(.white)
                Text(draft.deviceKeyFingerprint)
                    .font(.system(size: 15, design: .monospaced))
                    .foregroundStyle(.white)
                    .textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)
                field("粘贴 luvia3: 码", text: $inviteURI, prompt: "luvia3:", focus: .code)
                    .disabled(inviteBusy)
                Button(action: { redeem(inviteURI) }) {
                    if inviteBusy {
                        ProgressView().tint(.white)
                    } else {
                        Text("提交给电脑").frame(maxWidth: .infinity)
                    }
                }
                .buttonStyle(.borderedProminent)
                .tint(PairColor.blue)
                .disabled(inviteBusy || inviteURI.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                Button("扫码") { scanning = true }
                    .buttonStyle(.bordered)
                    .tint(.white)
                    .disabled(inviteBusy)
                Button("放弃这把密钥", role: .destructive, action: abandonInvite)
            } else {
                field("设备名称", text: $deviceName, prompt: "", focus: .name)
                Button(action: begin) {
                    Text("准备设备密钥").frame(maxWidth: .infinity)
                }
                .buttonStyle(.borderedProminent)
                .tint(PairColor.blue)
            }
            if let inviteError {
                Text(inviteError)
                    .font(.system(size: 13))
                    .foregroundStyle(Color(hex: "FF3B30"))
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
        }
    }

    private var chrome: some View {
        HStack {
            if stage == .choose {
                if let onClose {
                    chromeButton("chevron.left", label: "返回", action: onClose)
                }
            } else {
                chromeButton("chevron.left", label: "返回") {
                    if stage == .login {
                        abandonLogin()
                    } else {
                        abandonInvite()
                    }
                }
            }
            Spacer()
        }
        .padding(.horizontal, 16)
        .padding(.top, 8)
    }

    private func field(_ title: String, text: Binding<String>, prompt: String, focus field: PairFocus) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(title)
                .font(.system(size: 13, weight: .semibold))
                .foregroundStyle(PairColor.label2)
            TextField(prompt, text: text)
                .focused($focus, equals: field)
                .textInputAutocapitalization(.never)
                .autocorrectionDisabled()
                .textFieldStyle(.plain)
                .font(.system(size: 15, design: .monospaced))
                .foregroundStyle(.white)
                .padding(.horizontal, 14)
                .frame(height: 44)
                .pairGlass(
                    in: RoundedRectangle(cornerRadius: 16, style: .continuous),
                    fill: Color(red: 20 / 255, green: 24 / 255, blue: 32 / 255).opacity(0.72)
                )
        }
    }

    private func observe() {
        guard !loginBusy else { return }
        dismissKeyboard()
        loginBusy = true
        loginError = nil
        observed = nil
        let epoch = loginEpoch
        let address = address
        let port = port
        loginTask = _Concurrency.Task {
            let result = await model.observeTailnetAccount(address: address, port: port, username: "")
            await MainActor.run {
                guard epoch == loginEpoch else { return }
                loginBusy = false
                switch result {
                case .success(let value):
                    observed = value
                case .failure(let error):
                    loginError = error.message
                }
            }
        }
    }

    private func accept() {
        guard !loginBusy, let observed else { return }
        dismissKeyboard()
        loginBusy = true
        loginError = nil
        let epoch = loginEpoch
        let confirmed = observed.fingerprint
        let accepted = observed
        loginTask = _Concurrency.Task {
            let result = await model.confirmTailnetAccount(observed: accepted, confirmedFingerprint: confirmed)
            await MainActor.run {
                guard epoch == loginEpoch else { return }
                loginBusy = false
                switch result {
                case .success(let profile):
                    finished = true
                    model.openPairedHost(profile)
                    onPaired()
                case .failure(let error):
                    loginError = error.message
                }
            }
        }
    }

    private func abandonLogin() {
        loginEpoch += 1
        loginTask?.cancel()
        loginTask = nil
        model.cancelInFlightInstall()
        loginBusy = false
        observed = nil
        loginError = nil
        requested = .choose
    }

    private func begin() {
        dismissKeyboard()
        inviteError = nil
        switch model.beginInvite(deviceName: deviceName) {
        case .success(let value):
            draft = value
        case .failure(let error):
            inviteError = error.message
        }
    }

    private func redeem(_ raw: String) {
        guard !inviteBusy, let draft else { return }
        guard !raw.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return }
        dismissKeyboard()
        inviteBusy = true
        inviteError = nil
        let epoch = inviteEpoch
        let current = draft
        inviteTask = _Concurrency.Task {
            let result = await model.redeemDeviceInvite(draft: current, uri: raw)
            await MainActor.run {
                guard epoch == inviteEpoch else { return }
                inviteBusy = false
                switch result {
                case .success(let profile):
                    finished = true
                    model.openPairedHost(profile)
                    onPaired()
                case .failure(let error):
                    inviteError = error.message
                }
            }
        }
    }

    private func abandonInvite() {
        inviteEpoch += 1
        inviteTask?.cancel()
        inviteTask = nil
        model.cancelInFlightInstall()
        inviteBusy = false
        draft = nil
        inviteURI = ""
        inviteError = nil
        requested = .choose
    }

    private func chromeButton(_ systemName: String, label: String, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Image(systemName: systemName)
                .font(.system(size: 17, weight: .semibold))
                .foregroundStyle(.white)
                .frame(width: 44, height: 44)
                .pairGlass(
                    in: Circle(),
                    fill: Color(red: 40 / 255, green: 40 / 255, blue: 44 / 255).opacity(0.55)
                )
        }
        .buttonStyle(.plain)
        .accessibilityLabel(label)
    }

    private func dismissKeyboard() {
        focus = nil
        UIApplication.shared.sendAction(#selector(UIResponder.resignFirstResponder), to: nil, from: nil, for: nil)
    }
}

private enum PairStage {
    case choose
    case login
    case invite
}

private enum PairFocus: Hashable {
    case address
    case port
    case name
    case code
}

private enum PairingIdentity {
    static var deviceLabel: String {
        let name = UIDevice.current.name.trimmingCharacters(in: .whitespacesAndNewlines)
        return name.isEmpty ? "iPhone" : name
    }
}

private enum PairColor {
    static let stage = ChatPalette.pairBackground
    static let blue = Color(hex: "0A84FF")
    static let label2 = Color.white.opacity(0.6)
}

private extension View {
    func pairGlass<S: InsettableShape>(
        in shape: S,
        fill: Color = Color(red: 58 / 255, green: 58 / 255, blue: 64 / 255).opacity(0.58)
    ) -> some View {
        background(fill, in: shape)
            .background(.ultraThinMaterial, in: shape)
            .overlay {
                shape.strokeBorder(
                    LinearGradient(
                        colors: [Color.white.opacity(0.32), Color.white.opacity(0.08)],
                        startPoint: .top,
                        endPoint: .bottom
                    ),
                    lineWidth: 0.7
                )
            }
    }
}
