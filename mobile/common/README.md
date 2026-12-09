# Kubuno mobile - common

The code shared by the Android and iOS apps. It holds the **Rust** mobile engine (the Kotlin Multiplatform
conversion that was once planned here has been replaced by it):

| Crate | Role |
|---|---|
| [`kubuno-mobile-render`](kubuno-mobile-render) | the portable renderer: parses a `.kbview` screen, lays it out (flexbox) and paints it on the CPU, with colour emoji and touch gestures (tap, long press, drag, pinch) |
| [`kubuno-mobile-account`](kubuno-mobile-account) | the device accounts and their session on the server |
| [`kubuno-mobile-signin`](kubuno-mobile-signin) | the sign-in screens and flow shared by every app |
| [`kubuno-mobile-platform`](kubuno-mobile-platform) | the platform services: per-app private storage, clipboard, file and photo picker, save / open with / share, camera, local notifications |
| [`kubuno-mobile-bench`](kubuno-mobile-bench/README.md) | the renderer's benchmark: frame time, memory and pixel output |

Each crate has a Visual Studio project (`.rsproj`) in the mobile Rust workspace (`../Cargo.toml`). The apps
themselves live in their module's repository, under `<module>/mobile/`; see [`../README.md`](../README.md) for the
whole picture. The Android and iOS specific parts are in [`../android`](../android) and [`../ios`](../ios).
