# Changelog

All notable changes to the **Kubuno mobile Rust crates** (`kubuno-mobile-render`, `kubuno-mobile-account`,
`kubuno-mobile-signin`, `kubuno-mobile-shell-android`, `kubuno-mobile-shell-ios`) are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and this
project adheres to [Semantic Versioning](https://semver.org/). The crates are consumed by the modules' `mobile/`
workspaces as git dependencies pinned on a `mobile-vX.Y.Z` tag of this repository.

## [Unreleased]

## [0.1.6-alpha] - 2026-12-09

### Added
- Multiline text fields: `TextArea`, or a `TextField` with `Multiline="True"` / `AcceptsReturn="True"` (the desktop's names). The text wraps to the field's width, Enter inserts a line break (`AcceptsReturn="false"` makes it submit again), the height follows the text between `MinLines` (default 3) and `MaxLines`, and a field shorter than its text scrolls by whole lines to keep the caret in view. `WordWrap="false"` / `TextWrapping="NoWrap"` stops the wrapping. `OnTextChanged`, `x:Name` and `Text="{Bind ...}"` work as for a single-line field.
- A caret in multiline fields: new `InputKey` variants `Left`, `Right`, `Up`, `Down` (the column is kept across lines), `Home`, `End` and `Delete`; text is inserted and deleted at the caret, and a tap puts it under the finger. The Android shell maps the D-pad, Home, End and forward-delete keys, the iOS shell the arrow, Home, End and Delete keys. `input_set_value` with the text a field already holds no longer moves its caret.
- Inline rich text: a `TextBlock` / `Label` may contain `Run`, `Span`, `Bold`, `Italic`, `Underline`, `Strikethrough` and `LineBreak`. Runs take `FontWeight`, `FontStyle`, `TextDecorations`, `ForeColor` (`Foreground`), `Background` (`Highlight`) and `FontSize`, any of which may be bound, as may `Run.Text`. The runs wrap across each other and a line is as tall as its tallest run.
- `MinHeight` and `MaxHeight` on any element, and `TextWrapping="Wrap"` as an alias of `Overflow="Wrap"` on a plain text block.
- The `RotateCcw` icon.
- `FieldSpec::multiline` / `accepts_return`, `FieldGeometry` and `Hit::geometry` (where a multiline field's text sits); `FontHandle` is now `Clone`.

## [0.1.5-alpha] - 2026-12-09

### Fixed
- The `Navigation` and `Inbox` icons are drawn again: their outlines were malformed and rendered nothing. A test now checks that every icon of the table parses.
- A docked child (`Dock="Top"`, `Bottom`, `Left`, `Right`) whose `Visible` is false no longer makes the whole page fail to render: it is skipped and the remaining children dock as if it were absent.
- Layout tests now pin that hidden children of a `Stack` take no size and no `Gap` slot, and are neither hit-testable nor painted.

## [0.1.4-alpha] - 2026-12-09

### Added
- Platform services: geolocation (`location::available`, `permission`, `request_permission`, `current_position` / `current_position_async`, `watch` returning a `WatchHandle` that stops on drop; `Position`, `LocationOptions`, `Accuracy`; test double `ScriptedLocator`). New `PlatformError::Unavailable` and `PlatformError::Timeout`. Android: `LocationManager` through JNI with a runtime fine / coarse permission prompt; the Java glue gains `KubunoLocation` (the listener) and a permission-result store in `KubunoActivity`, and `java/build-apk.sh` now compiles every class of the glue. iOS: `CLLocationManager` through objc2 (when-in-use authorisation). A module that uses it adds `ACCESS_FINE_LOCATION` and `ACCESS_COARSE_LOCATION` to its cargo-apk metadata (Android) and `NSLocationWhenInUseUsageDescription` to its `Info.plist` (iOS); see the README.

## [0.1.3-alpha] - 2026-12-09

### Added
- Android: the file / photo picker and the camera now work (`picker_available()` and `capture_available()` are true). The shell ships one tiny Java class, `com.kubuno.mobile.KubunoActivity` (a `NativeActivity` subclass, about 40 lines), that keeps `onActivityResult` and `onNewIntent` for Rust. The picker uses `ACTION_OPEN_DOCUMENT` (no permission; several files, MIME filters; bytes read through a file descriptor); the camera uses `ACTION_IMAGE_CAPTURE` / `ACTION_VIDEO_CAPTURE` writing to a MediaStore row (Android 10+, no permission, no FileProvider). Without the glue in the manifest both stay `Unsupported` with a message naming what to declare.
- Android: `java/build-apk.sh` builds an APK with the glue: it compiles the Java to `classes.dex` (JDK 17+ and the Android SDK's `d8`), runs `cargo apk build` and adds the dex, then zipaligns and signs again. A module's Android crate adds `has_code = true`, the activity `name` / `launch_mode = "singleTop"` and the `POST_NOTIFICATIONS` permission to its cargo-apk metadata (see the README).

### Changed
- Android: the shared strings of `core-ui` and `core-viewer` now have an English baseline (`values/`) with French in `values-fr/` (thanks to Phoenix-Grand, GitHub PR #1). The Rust sign-in screens keep their French texts until the mobile renderer supports resources.
- `java/build-apk.sh` now finds the workspace's target directory itself (a module's Android crate builds into its workspace `target/`), and `java/module-build-apk.sh` is a template for the wrapper each module commits as `mobile/android/build-apk.sh`: it locates the shell crate cargo fetched for the pinned tag (`cargo metadata`) and runs this script, so an APK with the glue builds from a module repository without a core checkout.
- README: the Rust engine, shells and platform services are presented as the architecture (apps: chat, drive, mail, maps, office, photos); the Kotlin libraries are marked legacy.
- Android: a tap on a notification while the app is already running is now delivered to the tap handler (`onNewIntent` is forwarded; the activity is `singleTop`).

## [0.1.2-alpha] - 2026-12-09

### Changed
- The renderer now builds on tiny-skia 0.12 and skrifa 0.44, the versions the desktop pins, so the two renderers share the colour-glyph painter of `kubuno-render-core`.

### Added
- New crate `kubuno-mobile-platform`: the platform services of the mobile apps as small portable APIs (trait + facade + safe fallback), installed by the Android and iOS shells before the app's `setup`. First service: per-app private storage (`app_files_dir`, `app_cache_dir`, `AppDir` with traversal-safe relative paths and atomic writes), so apps can keep an offline cache or a local database without abusing the secret store.
- Platform services: clipboard text (`set_clipboard_text`, `clipboard_text`; Android `ClipboardManager` through JNI, iOS `UIPasteboard` through objc2, in-memory fallback elsewhere).
- Platform services: file / photo picker (`pick_files`, `PickRequest`, `PickedFile` with piece-wise `read_at` / `reader()` matching the module apps' upload hooks). iOS: `UIDocumentPickerViewController` through objc2. Android: reports `Unsupported` - the picked file comes back through `Activity.onActivityResult`, which a pure-Rust NativeActivity cannot receive without a small Java/Kotlin glue.
- Platform services: save to user storage (`save_file`), "open with" (`open_file`), share sheet (`share_file`, `share_text`) and `open_url` (only http, https, mailto, tel). Android: MediaStore `Download` plus Intent choosers through JNI (Android 10+); iOS: "save to Files" sheet, `UIActivityViewController` and `openURL` through objc2.
- Platform services: camera capture (`capture`, `CaptureKind::{Photo, Video}`), returning a `PickedFile` like the picker. iOS: `UIImagePickerController` (camera source) through objc2; Android: `Unsupported` for the same `onActivityResult` reason as the picker.
- Platform services: local notifications (`post_notification`, `cancel_notification`, permission query / request, `set_tap_handler` for the tap callback). Android: `NotificationManager` with a notification channel through JNI (a tap that recreates the activity is reported; a tap while the app already runs is not, as `NativeActivity` does not forward `onNewIntent`); iOS: `UNUserNotificationCenter` and a delegate class through objc2. Remote push (FCM / APNs) is not provided.
- Colour emoji: text now draws the characters the text font lacks from the system emoji font (`FontHandle::with_emoji`; the Android shell loads NotoColorEmoji - COLR v1 on Android 13+, CBDT PNG bitmaps before - and the iOS shell Apple Color Emoji, sbix PNG bitmaps). Emoji count in text measuring and wrapping. No ligature shaping: ZWJ sequences draw as their components, variation selectors and skin-tone modifiers are not drawn. The painter is shared with the desktop through `kubuno-render-core` (feature `color` / `color-bitmap`).
- Long press: a view element can declare `OnLongPress="handler"`; a finger held still for 500 ms on it (or on a descendant without its own) fires the handler once, through `App::on_event`, and the lift is then not a tap. Portable recogniser `PressTracker` (tap / long press / drag, injected clock) and `ViewRenderer::resolve_long_press`, wired into the Android and iOS shells.
- Renderer: a registered image (`register_dynamic_image`) may now be a PNG as well as a JPEG, so the server thumbnails of transparent images show in a row or a viewer. An over-large PNG is refused from its header, before any decoding.

## [0.1.1-alpha] - 2026-12-09

### Added
- First tagged release of the Rust mobile client: the portable renderer (`.kbview`/`.kbcontrol` laid out with taffy
  and painted on the CPU with tiny-skia, sharing its raster engine with the desktop through `kubuno-render-core`),
  the account and sign-in flow, and the Android (NativeActivity) and iOS (winit) shells.
- Modules can now depend on these crates through the `mobile-v0.1.1-alpha` tag instead of a sibling checkout of
  this repository.
