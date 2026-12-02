import SwiftUI
import UIKit
import UserNotifications

final class AppDelegate: NSObject, UIApplicationDelegate, UNUserNotificationCenterDelegate {
    weak var model: AppModel?
    private var pendingUserInfo: [AnyHashable: Any]?
    private var pendingRegistration: Result<Data, Error>?

    func application(
        _ application: UIApplication,
        didFinishLaunchingWithOptions launchOptions: [UIApplication.LaunchOptionsKey: Any]? = nil
    ) -> Bool {
        TerminalFont.register()
        UNUserNotificationCenter.current().delegate = self
        if let userInfo = launchOptions?[.remoteNotification] as? [AnyHashable: Any] {
            pendingUserInfo = userInfo
        }
        return true
    }

    func application(_ application: UIApplication, didRegisterForRemoteNotificationsWithDeviceToken deviceToken: Data) {
        pendingRegistration = .success(deviceToken)
        deliverRegistration()
    }

    func application(_ application: UIApplication, didFailToRegisterForRemoteNotificationsWithError error: Error) {
        pendingRegistration = .failure(error)
        deliverRegistration()
    }

    private func deliverRegistration() {
        guard let model, let pendingRegistration else { return }
        self.pendingRegistration = nil
        switch pendingRegistration {
        case .success(let token): model.didRegisterPushToken(token)
        case .failure(let error): model.didFailPushRegistration(error.localizedDescription)
        }
    }

    func bind(_ model: AppModel) {
        self.model = model
        deliverRegistration()
        flushPending()
    }

    func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        didReceive response: UNNotificationResponse,
        withCompletionHandler completionHandler: @escaping () -> Void
    ) {
        handle(response.notification.request.content.userInfo)
        completionHandler()
    }

    func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        willPresent notification: UNNotification,
        withCompletionHandler completionHandler: @escaping (UNNotificationPresentationOptions) -> Void
    ) {
        completionHandler([.banner, .sound, .list])
    }

    private func handle(_ userInfo: [AnyHashable: Any]) {
        if let model {
            _Concurrency.Task { @MainActor in
                model.handlePushUserInfo(userInfo)
            }
        } else {
            pendingUserInfo = userInfo
        }
    }

    private func flushPending() {
        guard let model, let pendingUserInfo else { return }
        let info = pendingUserInfo
        self.pendingUserInfo = nil
        _Concurrency.Task { @MainActor in
            model.handlePushUserInfo(info)
        }
    }

}

@main
struct LuviaApp: App {
    @UIApplicationDelegateAdaptor(AppDelegate.self) private var appDelegate
    @State private var model = AppModel()

    init() {
        TerminalFont.register()
        TerminalFont.prewarm()
    }
    var body: some Scene {
        WindowGroup {
            ContentView(model: model)
                .onAppear { appDelegate.bind(model) }
        }
    }
}
