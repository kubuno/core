# Kubuno - Mobile foundation

The foundation of the Kubuno mobile apps. The apps are **Rust apps** (UI in `.kbview` screens, rendered by a portable
engine) built on the shared engine, the shells and the platform services described below; they live in their module's
repository, under `<module>/mobile/` (today: chat, drive, mail, maps, office, photos) and depend on the crates of this
folder by git tag (`mobile-v<version>`). The Kotlin / Compose libraries (`core-api`, `core-account`, `core-ui`,
`core-viewer`, `core-vectors`) are the **legacy** stack: they are kept, and still published as Maven artifacts, only
while the apps finish migrating to the Rust engine, then they go away.

This folder used to be the separate `kubuno/mobile` repository; it moved here in October 2026 with its history
(each app moved to its module's repository the same way).

## Layout

```
mobile/
  settings.gradle.kts, build.gradle.kts, gradle/   the Gradle root (one multi-project build)
  Cargo.toml                                        the Rust client workspace (Visual Studio; see below)
  common/    the code shared by Android and iOS (Kotlin libs, and the Rust renderer kubuno-mobile-render)
  android/   the Android libraries (Kotlin), and the Rust shell kubuno-mobile-shell-android
  ios/       what iOS does differently (phase 2)
```

The rule is the one of the whole repository: `common/` carries everything that can be shared, the OS folders only
override. The Kotlin/JVM libraries all sit in `android/` today (the conversion to Kotlin Multiplatform moves them into
`common/`, plan below). The Rust client (next section) follows the same rule in its own Cargo workspace.

## Rust engine and shells (Visual Studio)

`mobile/` hosts the **shared engine of the Rust mobile apps**, built from Visual
Studio exactly like Kubuno Desktop (one Cargo workspace, `.rsproj` per crate, `common/` + per-OS folders) - Path B of
the study `vskubuno/docs/MOBILE-RUST-FEASIBILITY.md`: the UI is a set of `.kbview` screens rendered by a portable Rust
engine, no Java/Kotlin UI, no webview - the same "one view language, native renderers" identity as web and desktop.
It holds **no app**: each module's mobile app lives in that module's repository (`<module>/mobile`, laid out like its
desktop app: `common/`, `android/`, `ios/`) - Drive, Mail, Photos, Maps, Chat, Office Documents.

```
mobile/Cargo.toml                                    the mobile Rust workspace (independent of desktop/, server/)
  common/kubuno-mobile-render         (Kubuno.Mobile.Render.rsproj)          the portable renderer: parses a
                                      .kbview with the shared view grammar (kubuno-desktop-views-syntax, by path from
                                      ../desktop/common), lays it out with taffy (CSS flexbox, like the web design
                                      surface) once per view state, and paints it on the CPU with tiny-skia into the
                                      frame buffer the shell hands it, repainting only the rows that changed
                                      (ViewRenderer); no window system, no GPU
  common/kubuno-mobile-platform       (Kubuno.Mobile.Platform.rsproj)        the platform services (see "Platform services")
  common/kubuno-mobile-bench          (Kubuno.Mobile.Bench.rsproj)           the renderer's benchmark: frame time, memory
                                      and pixel output of real screens, on every OS (see its README)
  android/kubuno-mobile-shell-android (Kubuno.Mobile.Shell.Android.rsproj)   the Android shell, a library: a pure-Rust
                                      NativeActivity (window, font, touch gestures, render loop) painting straight into
                                      the window's buffers (ANativeWindow_lock)
  ios/kubuno-mobile-shell-ios         (Kubuno.Mobile.Shell.Ios.rsproj)       the iOS shell, a library: winit (UIWindow,
                                      safe area, font, render loop) showing the frame through the view's Core Animation
                                      layer; built on a Mac
```

**How a module's app plugs in.** Its `common` crate declares an `App { id, label, views, setup }` (the screens, in
order) and, in `setup`, registers what the renderer does not provide itself: its own controls as **host controls**
(`HostControl` + `register_host_control`: the app paints them through a `HostCanvas`, can be a full-bleed background
layer under the floating content, draw an overlay above everything, and receives the shell's pan / pinch gestures -
Maps' interactive map, for instance) and the **images** its screens show (`register_image`). Its `android` crate is
the APK (its `android_main` calls `kubuno_mobile_shell_android::run(app, APP)`, and its Cargo metadata carries the
package id, label and launcher icon); its `ios` crate's `main` calls `kubuno_mobile_shell_ios::run(APP)`.

The shells keep a standalone demo (feature `standalone`, on by default) showing the renderer's sample screen
(`views/home.kbview`), to try the engine without any module. Build it (on a machine with the Android SDK/NDK):

```powershell
$env:CARGO_TARGET_DIR = 'C:\kubuno-build\desktop-target'   # shared with desktop builds
cd mobile/android/kubuno-mobile-shell-android
bash java/build-apk.sh --target x86_64-linux-android     # emulator; aarch64-linux-android for devices (see "Android Java glue")
```

The legacy Kotlin libraries and the Rust engine coexist during the migration: Gradle ignores `Cargo.toml`, Cargo ignores
Gradle's build files.

## Text controls

Besides the layout and box attributes shared by every element (`Width`, `Height`, `MinHeight`, `MaxHeight`, `Margin`,
`Padding`, `BackColor`, `CornerRadius`...), the renderer's text controls read these attributes.

**`TextBlock` / `Label`** - `Text` (or the element's text content), `Role` (size), `FontWeight`, `ForeColor`, `TextAlign`
(9 positions). A plain block is cut with an ellipsis; `Overflow="Wrap"` or `TextWrapping="Wrap"` wraps it.

**Inline rich text** - a `TextBlock` that contains inline elements is a paragraph of styled runs, wrapped across the
runs (a word that continues over two runs is not split; a line is as tall as its tallest run; `TextWrapping="NoWrap"`
turns the wrapping off).

```xml
<TextBlock Role="Body">
  Plain, <Bold>bold</Bold>, <Italic>italic</Italic>, <Underline>underlined</Underline>
  <Run Text="{Bind name}" FontWeight="Bold" ForeColor="#d93025" TextDecorations="Underline"/>.
  <LineBreak/>
  <Span FontStyle="Italic" FontSize="12">styles every run inside it</Span>
</TextBlock>
```

| Element | Meaning |
| --- | --- |
| `Run` | one run: `Text` (may be `{Bind ...}`) or its text content |
| `Span` | a container whose style its content inherits |
| `Bold`, `Italic`, `Underline`, `Strikethrough` | a `Span` with that style |
| `LineBreak` | a forced line break |

Run attributes (all may be bound): `FontWeight` (`Bold`, `SemiBold`... or `Normal`), `FontStyle` (`Italic` or `Normal`;
italic is synthesised by shearing the glyphs), `TextDecorations` (`Underline`, `Strikethrough`, `None`), `ForeColor`
(alias `Foreground`), `Background` (alias `Highlight`, a colour behind the run), `FontSize` (logical px). White space
collapses as in XAML. A block with no inline element takes the plain path.

**`SearchField`, `TextField`** - single line: `x:Name` (the key of its value and focus), `Text`, `Placeholder`, `Label`,
`LeftIcon`, `InputType="Password"` / `UseSystemPasswordChar` / `PasswordChar`, `MaxLength`, `TabIndex`, `ReadOnly`,
`OnTextChanged`, `OnKeyDown` (Enter), `OnSearch`.

**Multiline text** - `TextArea`, or a `TextField` with `Multiline="True"` or `AcceptsReturn="True"` (the desktop's
names). It wraps the text to its width and its height follows the text between `MinLines` (default 3) and `MaxLines`
(default: unlimited); past that, or with a fixed `Height`, it scrolls by whole lines to keep the caret in view.

| Attribute | Default | Meaning |
| --- | --- | --- |
| `AcceptsReturn` | `true` | Enter inserts a line break; `false` makes Enter submit like a `TextField` (`OnKeyDown`, next field) |
| `WordWrap` / `TextWrapping` | `true` / `Wrap` | `false` / `NoWrap`: lines are not wrapped, a long line is cut at the edge |
| `MinLines`, `MaxLines` | 3, none | the height range, in lines |
| `MinHeight`, `MaxHeight` | none | bound the box in logical px (any element) |

The same `x:Name`, `Text`, `Placeholder`, `Label`, `LeftIcon`, `MaxLength`, `OnTextChanged` as a `TextField`. The value
is the text with `\n` line breaks. Binding is two-way the same way as for a single-line field: `Text="{Bind doc}"` is the
starting value, `OnTextChanged` hands the app the whole new text, and the app may echo it back with
`input_set_value` (setting the text the field already holds does not move the caret). The caret moves with the engine's
`InputKey::Left`, `Right`, `Up`, `Down` (it keeps its column), `Home`, `End` and `Delete`, and a tap puts it under the
finger; the shells translate the arrow, Home, End and forward-delete keys of an external keyboard, while the soft
keyboard (and any input method) keeps going through the same text and Enter keys as for a single-line field.

## Platform services

`common/kubuno-mobile-platform` gives the apps the OS capabilities the renderer does not have, as small portable APIs:
a trait, a free-function facade, a safe fallback and a test double per capability. The shells install the real
implementations before the app's `setup` (Android through JNI on the NativeActivity plus one small Java class; iOS through objc2); an app
only calls the facade and never sees the OS. Every call that shows a system UI is asynchronous (a `done` callback on an
unspecified thread: hand the result to the UI thread with `post_ui`).

| Capability | API (`kubuno_mobile_platform::`) | Android | iOS |
|---|---|---|---|
| Private storage | `storage::{app_files_dir, app_cache_dir, AppDir}` | `<files>/kubuno-app`, `cache/` | `Library/Application Support`, `Library/Caches` |
| Clipboard (text) | `clipboard::{set_clipboard_text, clipboard_text}` | `ClipboardManager` | `UIPasteboard` |
| File / photo picker | `picker::{pick_files, PickRequest, PickedFile}` | `ACTION_OPEN_DOCUMENT` (needs the Java glue) | `UIDocumentPickerViewController` |
| Camera capture | `camera::{capture, CaptureKind}` | `ACTION_IMAGE_CAPTURE` / `VIDEO_CAPTURE` into MediaStore (Android 10+, needs the Java glue) | `UIImagePickerController` |
| Save, open with, share, open link | `export::{save_file, open_file, share_file, share_text, open_url}` | MediaStore `Download` + Intent choosers (Android 10+) | "save to Files" sheet, `UIActivityViewController`, `openURL` |
| Local notifications | `notify::{post_notification, set_tap_handler, ...}` | `NotificationManager` + channel | `UNUserNotificationCenter` |
| Geolocation | `location::{available, permission, request_permission, current_position, current_position_async, watch}` | `LocationManager` + `KubunoLocation` listener (needs the Java glue) | `CLLocationManager` (when in use) |

Outside the services: `OnLongPress="handler"` on any view element (a finger held still for 500 ms; arrives through
`App::on_event` like a tap) and colour emoji in text (`FontHandle::with_emoji`, loaded by the shells).

**Android Java glue.** A pure-Rust `NativeActivity` cannot receive `Activity.onActivityResult` (picker, camera) or
`onNewIntent`, so the APK carries one ~40-line Java class, `com.kubuno.mobile.KubunoActivity`
(`android/kubuno-mobile-shell-android/java/`), a `NativeActivity` subclass that only stores those two and exposes them;
the shell reads them when the activity resumes (the system delivers both before `onResume`) and completes the pending
`pick_files` / `capture` callback. Modules never touch it. Without it in the manifest `picker_available()` /
`capture_available()` are `false` (`Unsupported`, with the message saying what to declare).
- Picker: `ACTION_OPEN_DOCUMENT`, no permission; the bytes are read through a file descriptor (`pread`), so a large video is
  never loaded whole. A provider that hands out a non-seekable stream cannot be read piece-wise.
- Camera: the shell inserts a row in MediaStore (`Pictures/Kubuno`, `Movies/Kubuno`) and passes its `content://` URI as
  `EXTRA_OUTPUT`. Chosen over a `FileProvider` (needs androidx or a provider subclass plus a manifest entry): no extra
  manifest entry and no permission on Android 10+. The shot stays in the gallery like any camera photo; a cancelled capture's
  row is deleted. Android 9 and older report the camera unavailable.

**Geolocation.** `location::current_position(opts)` (blocking, one fix: not from the UI thread; `current_position_async` for the UI thread), `location::watch(opts, callback) -> WatchHandle` (continuous fixes, stopped when the handle is dropped) and the permission pair `permission()` / `request_permission(done)`. A `Position` carries `latitude`, `longitude`, `accuracy_m`, optional `altitude_m`, `heading_deg` and `speed_mps`, and a `timestamp`. `LocationOptions` sets the accuracy (`Coarse`, `Balanced`, `High`), the one-shot timeout, an accepted cache age and, for a watch, the minimum interval and distance. Errors: `Unsupported`, `PermissionDenied`, `Unavailable` (location services off) and `Timeout`. Reading a position never shows the prompt: call `request_permission` first.
- Android: `LocationManager` through JNI. The glue grows by `KubunoLocation` (the `LocationListener`, forwarding to Rust through two natives registered with `RegisterNatives`) and an `onRequestPermissionsResult` store in `KubunoActivity`. The prompt asks for fine and coarse together, so the user may grant approximate only (then only the network provider runs). A one-shot waits for a fix accurate enough (50 m for `High`, 200 m for `Balanced`) and returns the best one at the timeout. Without the glue the service stays `Unsupported`.
- iOS: `CLLocationManager` through objc2 (`requestWhenInUseAuthorization`, one delegate class; `requestLocation` for a one-shot, `startUpdatingLocation` for a watch). Foreground only: background updates are not provided.
- Elsewhere: `Unsupported`. The test double is `ScriptedLocator` (script the permission and the answer, push fixes to the running watches with `emit`).

**Building an APK with the glue.** `cargo apk` cannot package Java, so use the script, from the app's Android crate
(JDK 17+ and Android SDK platform 34+ / build-tools 34+, found through `JAVA_HOME` / `ANDROID_HOME`, default
`C:\Android\jdk-17` and `C:\Android\sdk` on Windows; `ANDROID_NDK_ROOT` for cargo-apk):

```bash
bash <core>/mobile/android/kubuno-mobile-shell-android/java/build-apk.sh --target aarch64-linux-android   # [--release]
```

**From a module repository** (no core checkout): the module commits `mobile/android/build-apk.sh`, a copy of
`java/module-build-apk.sh`. It runs `cargo metadata` to find the shell crate cargo fetched for the pinned tag, then runs
that crate's `java/build-apk.sh` from the module's Android crate:

```bash
bash mobile/android/build-apk.sh --target aarch64-linux-android   # [--release]; KUBUNO_SHELL_DIR overrides the discovery
```

The glue exists from the tag `mobile-v0.1.3-alpha` on; a module pinned to an older tag gets a clear error.

It compiles the class to `classes.dex` (javac + d8), runs `cargo apk build` with your arguments, then adds the dex to the APK
and zipaligns and signs it again (debug key, or `CARGO_APK_RELEASE_KEYSTORE` with `--release`). Every module's Android crate
needs, in its cargo-apk metadata:

```toml
[package.metadata.android.application]
has_code = true
[package.metadata.android.application.activity]
name        = "com.kubuno.mobile.KubunoActivity"
launch_mode = "singleTop"          # a notification tap while the app runs reaches onNewIntent
[[package.metadata.android.uses_permission]]
name = "android.permission.POST_NOTIFICATIONS"   # Android 13+, if the app posts notifications
# an app that uses `location` declares both: the user may grant approximate only
[[package.metadata.android.uses_permission]]
name = "android.permission.ACCESS_FINE_LOCATION"
[[package.metadata.android.uses_permission]]
name = "android.permission.ACCESS_COARSE_LOCATION"
```

Visual Studio: the shell's `.rsproj` lists `java/` in the Solution Explorer but, like before, cannot build on the host (`ndk-sys`
only compiles for Android); the APK, glue included, comes from the script above.

**Notifications.** Local only. Remote push (FCM / APNs) is out of scope: it needs a push provider account, a per-app
device registration and a server-side sender that this repository does not have. Android 13+ needs
`android.permission.POST_NOTIFICATIONS` in the app's manifest; a tap while the app already runs is delivered too (the glue
forwards `onNewIntent`). The iOS `Info.plist` needs
`NSCameraUsageDescription` for the camera and `NSLocationWhenInUseUsageDescription` (the text of the prompt) for location.

Contracts are tested with the doubles (`ScriptedPicker`, `ScriptedCamera`, `RecordingExport`, `RecordingNotifier`,
`ScriptedLocator`, `MemoryClipboard`, `FixedStorage`); the OS implementations are compile-checked on the CI targets and need a device.

## The legacy Kotlin libraries

Kept during the migration to the Rust apps; new work goes to the Rust crates above.

Coordinates: `com.kubuno.mobile:<name>:<version>`, version = `kubunoMobileVersion` in `gradle.properties`.

| Library | Kind | What it holds |
|---|---|---|
| `core-api` | JVM | HTTP client (OkHttp 5 + Retrofit 3 + kotlinx.serialization), DTOs of the core, the `TokenManager` refresh state machine |
| `core-account` | Android | The shared device accounts: the `com.kubuno` `AccountManager` authenticator, encrypted sessions (Keystore), per-account clients, brokered tokens for sibling apps (Hilt) |
| `core-ui` | Android | The Kubuno Compose component library: design tokens, formatters, the shared shell (top bar, account panel) |
| `core-viewer` | Android | In-app viewers: image, PDF, text, audio/video |
| `core-vectors` | JVM, tests only | Runner for Kubuno's shared conformance vectors, for `testImplementation` |

A library moves here only when a second app needs it; a library used by one module stays with that module (Drive's
offline sync engine, for instance, lives in `drive/mobile/android/sync`).

## How the apps consume the libraries

**Published mode (default).** The libraries are published to the Maven package registry of the Kubuno GitLab
(project `kubuno/core`). A module app declares the group endpoint in its `settings.gradle.kts`:

```
http://gitlab.olinga.lan/api/v4/groups/kubuno/-/packages/maven      (group com.kubuno.mobile only)
```

and pins the version in its own `gradle/libs.versions.toml` (`kubunoMobile = "0.1.0"`). It needs no checkout of the
core. The registry is private: put a token able to read packages (a personal access token with `read_api`, or a
group deploy token with `read_package_registry`) in your **user** Gradle properties, never in a repository:

```properties
# ~/.gradle/gradle.properties (or %USERPROFILE%\.gradle\gradle.properties)
kubunoGitlabToken=<token>
# kubunoGitlabTokenHeader=Deploy-Token   # when the token is a deploy token
```

The environment variable `KUBUNO_GITLAB_TOKEN` works too. This mirrors the rest of Kubuno: modules consume the shared
Rust crates by git tag and the `@kubuno/*` packages from npm, never by linking a local checkout.

**Composite build (local development of the libraries, and the GitHub CI).** To build an app against a core checkout
instead (to try a library change before publishing it, or where the GitLab registry is out of reach), pass the
path of this folder:

```bash
./gradlew assembleDebug -Pkubuno.coreMobile=../../core/mobile     # or KUBUNO_CORE_MOBILE=...
```

Gradle then substitutes every `com.kubuno.mobile:*` dependency with the projects of this build (the version pinned by
the app is ignored). The GitHub workflows of the module repositories use this: they check out `kubuno/core` at the tag
`mobile-v<kubunoMobile>` pinned by the app, so a public build never needs the private registry.

Why both: a Maven repository is the only way for an app to build without the core's sources and with exact,
immutable versions, and the GitLab registry needs no new service (GitLab is the source of truth already, and access
is by token). GitHub runners cannot reach the GitLab on the local network, and GitHub Packages asks for a token even
to read public packages, so the public CI pins the same version through a tagged source checkout instead.

## Build and test

Requirements: JDK 17+ (21 recommended) and the Android SDK (platform 36, build-tools 35), with `ANDROID_HOME` set.

```bash
cd mobile
./gradlew build                 # compile + unit tests of every library
./gradlew test                  # unit tests only
./gradlew publishToMavenLocal   # try the libraries from ~/.m2 (add mavenLocal() to the app)
```

## Releasing the libraries

1. Record the changes in `../CHANGELOG.md` (`[Unreleased]`) and bump `kubunoMobileVersion` in `gradle.properties`.
2. Tag the core `mobile-v<version>` and push the tag to GitLab.
3. Publish from a machine with the Android SDK and a token allowed to write packages: `./gradlew publish`
   (target: `kubunoMavenPublishUrl`, default the `kubuno/core` project registry).
4. Bump `kubunoMobile` in the `gradle/libs.versions.toml` of the apps that need the new version.

A published version is immutable: never republish over an existing version, bump instead. The GitHub workflow
`.github/workflows/mobile.yml` builds and tests the libraries on every change under `mobile/` and on a `mobile-v*`
tag.

## Phase 2 - Kotlin Multiplatform and iOS

Phase 1 (done) was structural: the libraries moved here and each app moved to its module, with their history, and
everything still builds as Android Kotlin. Phase 2 makes `common/` real.

1. **Toolchain.** Add the Kotlin Multiplatform and Compose Multiplatform plugins to the version catalog (aligned on
   the Kotlin version already in use) and enable the `iosArm64` / `iosSimulatorArm64` targets. iOS binaries are built
   and signed on the Mac (Xcode, simulator; "Pair to Mac" from Windows); Android keeps building anywhere.
2. **`core-api` first** (no Android dependency): move it to `common/core-api` as a KMP module, replacing OkHttp and
   Retrofit with Ktor (OkHttp engine on Android, Darwin engine on iOS) behind the same `KubunoClient` surface. The
   `TokenManager` state machine and its tests move unchanged (`commonTest`). `core-vectors` follows.
3. **`core-ui` next**: Compose Multiplatform carries the components almost as they are; resources move to Compose
   resources; Material icons come from the multiplatform artifact. The Kubuno design tokens stay a single source.
4. **`core-account`**: the account model, the session store interface and the per-account client cache go to
   `common/`; the `AccountManager` authenticator and the Keystore stay in `android/`, the Keychain implementation
   goes to `ios/`. Hilt stays on Android; shared code takes plain constructor injection (or Koin) so it runs on iOS.
5. **`core-viewer`**: shared viewer chrome in `common/`; the players and renderers stay platform-specific
   (`media3` on Android, AVKit/PDFKit on iOS).
6. **The apps**, module by module, with Drive as the pilot: each `<module>/mobile/common` becomes the complete app
   (screens, view models, repositories), with Room replaced by a multiplatform store (Room KMP or SQLDelight);
   `<module>/mobile/android` shrinks to the `Application`/`Activity` entry point, WorkManager and the Android
   permissions; `<module>/mobile/ios` gets an Xcode project hosting the shared Compose UI.
7. **Releases**: the same `mobile-v*` tag builds the APK on Linux and the iOS build on a macOS runner.

The order keeps every step shippable: each library is converted behind an unchanged API, so the apps keep building
against the published artifacts while the conversion goes on.
