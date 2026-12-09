# Kubuno mobile - iOS

What iOS does differently in the shared mobile engine: [`kubuno-mobile-shell-ios`](kubuno-mobile-shell-ios), the iOS
shell of the Rust mobile apps. It is a library built on winit (`UIWindow`, safe area, system font, render loop) that
shows the frame of the portable renderer through the view's Core Animation layer, and implements the platform
services of [`kubuno-mobile-platform`](../common/kubuno-mobile-platform) with UIKit (clipboard, document and photo
picker, camera, share and open, local notifications).

Each module's iOS app is a thin crate in `<module>/mobile/ios` whose `main` calls `kubuno_mobile_shell_ios::run(APP)`.
iOS builds, signing and tests need a Mac with Xcode. The API specification of the platform (`kubuno/api-spec`)
also publishes a generated Swift client.
