# Portable Kubuno Desktop - audit and design study (Linux, macOS, Windows)

Status: study, 2026-10-16. Read-only audit of `core/desktop` (tag line `0.1.6-alpha`) and of the module apps that
build on it (`office/desktop`, `calendar/desktop`, `chat/desktop`, `maps/desktop`, `drive/desktop`), plus the mobile
renderer in `core/mobile`. No source file was changed to write it.

Goal set by the owner: the Kubuno desktop apps (Kubuno Documents first, then every module app) must **compile on
Linux and macOS and look exactly the same as on Windows**. Constraints: never Tauri / wry / tao, no WebView for UI
(winit is allowed), Linux identical on every desktop environment (GNOME, KDE, XFCE, MATE..., X11 and Wayland) with
Kubuno-drawn UI and client-side decorations, pixel parity with Windows (same fonts shipped, same layout metrics),
and the apps keep their `.kbview` views and code-behind unchanged.

Related documents: `vskubuno/docs/MOBILE-RUST-FEASIBILITY.md` (recommended a portable renderer spike; its `vello`
suggestion has since been invalidated by the mobile work, see section 3), `vskubuno/docs/MULTI-OS-AUDIT.md`
(server side and packaging), `vskubuno/docs/SHARED-CORES.md`, `desktop/BUILD.md`.

---

## 0. Summary

**The framework is much closer to portable than its folder name suggests.** Of the ~266k Rust lines in the 15
crates under `desktop/windows/`, roughly **20k lines (7-8 %) are genuine platform code** (window, message loop,
Direct2D/DirectWrite device code, OLE, UxTheme, printing, splash). The rest is either already free of `windows::`
(~69k lines in the six paint/host/view crates alone, plus the ~40k lines of views-ls, data, tools and header
controls) or only *names* Win32 types (~70k lines in files whose only Windows content is types such as
`D2D1_COLOR_F`, `IDWriteTextFormat`, `ID2D1Bitmap1`, `DWRITE_TEXT_ALIGNMENT`, `HWND`). The painting already flows
through two traits (`Canvas`, `ControlCanvas`; ~1,200 `&dyn` uses) and a recordable display list
(`kubuno_desktop_ui::graphics::display::Op`). Direct Direct2D/DirectWrite calls (~266) are concentrated in **~11
backend files of the framework** (plus 1-2 stray calls in 10 others) and **11 files of the office apps** (~183).

What blocks a Linux/macOS build today:

1. **Type leakage**: Direct2D/DirectWrite COM and struct types in every paint signature (`D2D1_COLOR_F` 749
   occurrences in 78 framework files, `IDWriteTextFormat` 144/34, `ID2D1Bitmap1` 74/17, `DWRITE_TEXT_ALIGNMENT`
   123/20; plus 103 / 16 / 18 occurrences in the office apps).
2. **The host** (`kubuno-desktop-controls/src/host`, 10.9k lines, 63 distinct window messages): Win32 windowing,
   nested modal message loops, popup windows, custom chrome, OLE drag and drop, IMM32, UI Automation, cursors,
   timers.
3. **Fonts that cannot ship**: the UI is set in *Segoe UI Variable* and *Segoe Fluent Icons* resolved from the
   system, documents default to *Arial / Times New Roman / Courier New / Georgia*. None may be redistributed to
   Linux or macOS, so **pixel parity requires bundling open fonts on all three systems, Windows included**.
4. **"System visuals"** of the WinForms replica controls are read live from Windows (`GetSysColor`,
   `GetSystemMetricsForDpi`, `SystemParametersInfoForDpi`, UxTheme parts: 95 call sites, 21 `draw_theme_part`
   calls over 16 theme classes).

**Recommended architecture (one approach):**

- A portable graphics vocabulary crate (`kubuno-desktop-gfx`, in `common/`) and a backend-neutral `Canvas`
  (same methods, portable types), migrated with a zero-churn type shim so Windows keeps building at every step.
- **One portable renderer on all three systems, Windows included**: CPU rasterisation with **tiny-skia** (the
  rasteriser the mobile renderer already ships), glyphs from **skrifa**, text layout/shaping with **parley**
  (+ fontique, harfrust), bundled fonts only, tile-level damage tracking driven by the existing display list,
  and a thin per-OS presenter (DXGI/DirectComposition, wl_shm, MIT-SHM, CALayer/IOSurface). Same code + same font
  files + same scale = the same pixels, by construction. Direct2D stays as a reference/fallback backend during the
  transition.
- **An own platform layer** (`kubuno-desktop-platform`) extracted from the Win32 host, with backends **Win32**
  (existing code), **Wayland** (smithay-client-toolkit + calloop), **X11** (x11rb) and **AppKit** (objc2). winit
  is used for the first spike only: it cannot run the framework's synchronous `ShowDialog` nested loops (45
  `show_dialog(` call sites) and lacks Wayland popups, window geometry for client-side shadows and owned windows.
- Platform services behind portable traits: clipboard (multi-format), IME, drag and drop, AccessKit adapters
  (`accesskit_unix`, `accesskit_macos`), file dialogs (portal / NSOpenPanel), printing (PDF + IPP to CUPS),
  notifications/tray, theme/accent.

**Plan:** M0 owner decisions (fonts) -> M1 de-Windows the paint types (Windows only, no visual change) -> M2
portable renderer + text + fonts (offscreen parity on 3 OS) -> M3 framework crates move to `common/` ->
M4 platform hosts (Linux, macOS) -> M5 platform services -> M6 Documents on Linux/macOS -> M7 Windows on the
portable renderer, then the other apps. **First spike (S1, ~2-3 person-weeks):** `kubuno-drive-desktop-app-controls`
compiled on the three systems against portable types, a tiny-skia + parley `Canvas`, a widget sheet rendered to PNG
on Windows/Linux/macOS (bit-exact across OS) and compared with the Direct2D rendering on Windows. **S2 (~2
person-weeks):** the platform-layer proof (window + nested modal dialog + popup overflowing the window) on GNOME
Wayland, GNOME Xorg and macOS.

Rough total to "Documents identical on Linux and macOS": **41-61 person-weeks** (section 5.4). Main risks: the
font decision (reverses an earlier owner decision), the visible change of text rendering on Windows, CPU
rasterisation cost at 4K, Wayland specifics, and the long tail of platform services.

---

## 1. Scope, method and definitions

### 1.1 What was measured

- Every crate of the desktop workspace (`core/desktop/Cargo.toml`: 19 crates in `common/`, 15 in `windows/`, one
  entry point each in `linux/` and `macos/`).
- The office desktop workspace (`office/desktop`: 9 `common/` crates, 8 `windows/` app crates), the other module
  apps (calendar, chat, maps, drive) for comparison.
- The mobile renderer `core/mobile/common/kubuno-mobile-render` and the iOS shell (winit).

Counts were taken with `grep`/`wc` over `*.rs` (scripts in Appendix A). "Occurrences" are token matches, not lines;
they are indicative (some patterns can match a non-Windows identifier) but the orders of magnitude and the file
lists were checked by hand on the main files.

### 1.2 What "pixel parity" means in this document

Two runs are at parity when, for the same view, data, theme, window size in DIP and scale factor, the **client
area** is identical pixel for pixel. Excluded by definition (drawn by the OS, not by Kubuno): the mouse cursor,
IME candidate windows, native file dialogs, the window drop shadow outside the client area, and Windows' Mica
backdrop (wallpaper-dependent even on Windows; parity is defined with `Backdrop::None`). Tolerance: bit-exact on
the same CPU architecture; at most 1/255 per channel on at most 0.1 % of pixels between x86_64 and aarch64
(floating point library differences, see risk R8).

Parity is only achievable with **the same rasteriser and the same font files on every OS** (section 4.4).

---

## 2. Audit

### 2.1 Workspace inventory

`desktop/windows/` crates (all `*.rs` of the crate, tests and examples included):

| Crate | Files | Lines | Files with `windows::` | Role |
|---|---:|---:|---:|---|
| kubuno-desktop-ui | 51 | 77,717 | 38 | design system: widgets, ribbon, dock, editors, rich text, color, `Graphics`, splash |
| kubuno-desktop-views | 93 | 61,668 | 12 | `.kbview` runtime, registry families, events router, design mode |
| kubuno-desktop-controls | 50 | 42,103 | 32 | WinForms replicas + **the host** (window, loop, input, DnD, a11y) + `Painter` |
| kubuno-desktop-gallery | 24 | 15,198 | 5 | the control gallery (UI reference app) |
| kubuno-desktop-views-ls | 36 | 15,117 | 0 | `.kbview` language server |
| kubuno-desktop-data | 42 | 11,389 | 0 (uses `windows-sys`) | data components |
| kubuno-desktop-shell | 60 | 9,151 | 9 | Kubuno Desktop's Windows face (tray, sync root, admin) |
| kubuno-desktop | 33 | 9,039 | 4 | the facade (`Application`, forms, file dialogs, `NotifyIcon`, popups) |
| kubuno-drive-desktop-app-controls | 69 | 6,220 | 10 | **`Canvas` trait**, `Renderer` (D3D11/DXGI/D2D/DComp), theme, vector icons, Files widgets |
| kubuno-desktop-data-tool | 23 | 4,956 | 0 | tool |
| kubuno-desktop-print | 14 | 4,288 | 6 | PrintDocument, preview, D2D print control over XPS, winspool |
| kubuno-desktop-shell-controls | 18 | 3,696 | 0 | header menus (waffle, account) |
| kubuno-desktop-header-data | 8 | 2,020 | 1 | launcher data |
| kubuno-desktop-app-storage-components | 12 | 1,926 | 0 (registry via `windows-sys`) | storage components |
| kubuno-desktop-resources | 7 | 1,200 | 1 | `.kbres` runtime (UI culture) |
| **Total** | **540** | **~265,700** | **~118** | |

`desktop/common/`: **19 crates, ~41,800 lines**, all building on Windows, Linux and macOS today (account and token
broker over named pipe / Unix socket, secrets via Credential Manager / Secret Service / Keychain, single instance
via named mutex / `flock`, app storage paths per OS, sync daemon and engine, the `.kbview` grammar, model, metadata
and macros, resources and data models, the web views compiler core). `linux/` and `macos/` hold an 11-line `main`
running the shell's app with `app::TextUi`.

Dependency spine (everything visual rests on the two bottom crates):

```
kubuno-drive-desktop-app-controls  (Canvas, Renderer, Theme, TextFormats, vector icons)
        ^
kubuno-desktop-controls            (ControlCanvas, Visuals, WinForms replicas, host/*)
        ^
kubuno-desktop-ui                  (design system, Graphics + display list)
        ^
kubuno-desktop-views               (.kbview runtime)        kubuno-desktop-print
        ^                                   ^
kubuno-desktop  (facade: Application, forms, dialogs, resources, storage, printing)
        ^
apps: kubuno-office-*, kubuno-calendar, chat, maps, kubuno-desktop-shell, gallery
```

### 2.2 Classification of the framework source (`src/` only)

| Crate | `src` lines | No `windows::` at all | Types only (no platform call) | In files with platform calls |
|---|---:|---:|---:|---:|
| kubuno-desktop-ui | 77,554 | 4,314 | 52,629 | 20,611 (14 files) |
| kubuno-desktop-views | 57,564 | 50,053 | 6,606 | 905 |
| kubuno-desktop-controls | 38,866 | 2,626 | 8,235 | 28,005 (24 files) |
| kubuno-drive-desktop-app-controls | 6,220 | 3,401 | 1,193 | 1,626 |
| kubuno-desktop | 7,517 | 6,793 | 128 | 596 |
| kubuno-desktop-print | 3,907 | 1,742 | 650 | 1,515 |

"Files with platform calls" overstates the work: most of those files contain 1-5 platform lines inside thousands
of portable lines. The files where platform code is the substance:

| File | Lines | Platform lines | What |
|---|---:|---:|---|
| controls/src/host/mod.rs | 4,154 | 260 | window class, wndproc, loops, popups, DWM, DPI |
| controls/src/host/input.rs | 1,158 | 36 | keyboard, wheel, clipboard text, IMM, timers, wakers |
| controls/src/host/painter.rs | 1,034 | 54 | the Direct2D `Painter` (`impl Canvas`, `impl ControlCanvas`) |
| controls/src/host/dnd.rs | 865 | 18 | OLE drop target and drag source |
| controls/src/host/{frame,form,backdrop,caption,chrome,window_tls,access,diagnostics,crash}.rs | 3,387 | ~70 | corners, Form properties, Mica, caption, UIA, logs |
| controls/src/icon_image.rs | 646 | 28 | icon bitmaps (D2D/WIC) |
| controls/src/theme.rs | 1,056 | 26 | UxTheme parts rendered into a DIB and uploaded |
| controls/src/system.rs | 853 | 9 | system colours, metrics, fonts |
| ui/src/splash/{window,art,mod}.rs | 2,571 | 85 | layered splash window on its own thread, software D2D |
| ui/src/graphics/d2d.rs | 506 | 43 | the `Graphics` (WinForms-like) Direct2D executor |
| app-controls/src/renderer.rs | 514 | 23 COM calls | D3D11 device, DXGI composition swap chain, D2D context, DComp, WIC, text formats |
| app-controls/src/themed_icon/mod.rs | 641 | 11 COM calls | SVG-path icons built as `ID2D1PathGeometry` |
| print/src/{engine,xps}.rs | 382 | ~25 | `ID2D1PrintControl`, XPS print job |
| kubuno-desktop/src/{file_dialog,notify_icon,popup}.rs | 838 | ~16 | IFileDialog, Shell_NotifyIcon |

Sum of the platform-substance files: **~19-20k lines**.

### 2.3 Windows API use by area (framework `desktop/windows/*` unless stated)

Format: occurrences / files, per crate.

| Area | Where (occurrences / files) | Notes |
|---|---|---|
| **Direct2D drawing** | ui 667/35, controls 493/21, app-controls 197/11, print 80/4, views 72/15, gallery 7/3 | Mostly `D2D1_COLOR_F` in signatures and constants; real device calls in ~12 files (2.2). `Matrix3x2` transforms 51/6, path geometries 16/5, command lists 12/3, layers 3/3, gradients 4/2, no effects. |
| **DirectWrite text** | ui 301/24, controls 162/11, app-controls 77/2, shell 3, views 4, gallery 2 | Text formats (`TextFormats`, 25 shared `IDWriteTextFormat`), `CreateTextLayout` in 4 files for measuring/drawing, **no DirectWrite hit-testing** (0 `HitTestPoint`/`HitTestTextPosition`), no explicit font fallback (0 `IDWriteFontFallback`), one system font collection enumeration (font picker). ribbon.rs, dock.rs and richtext.rs each create their own DWrite factory and format cache. |
| Caret / selection | `ui/src/fields/outlined.rs::index_at`, `ui/src/richtext.rs::offset_at_x`, `color.rs::index_at` | Computed by **prefix measurement** through `Canvas::measure` (portable as is). |
| **WIC / images** | controls 26/2, print 6/1, app-controls 17/1; office apps: images.rs in documents, presentations, spreadsheets, diagrams (raster) | PNG/JPEG decode to `ID2D1Bitmap1`; Documents also re-encodes (insert plan). |
| **Win32 windowing, loop** | controls 519/14, shell 68/4, ui 103/4, views 77/8, kubuno-desktop 35/5 | 63 distinct `WM_*` handled by the host (section 2.6). |
| **Keyboard / mouse / wheel** | controls 56/3, views 52/19, gallery 27/10, ui 17/4, kubuno-desktop 9/3 | Already abstracted: `host::InputEvent`, `host::vk` (Win32 VK values restated as plain `u16`), `Modifiers`, `Frame` (pointer, buttons, wheel in notches, click count). `vk::` is used 1,174 times in the framework and 248 in office: the codes are portable values, only their *source* is Win32. |
| Touch / pen | none | No `WM_POINTER`/touch handling today: mouse-promoted touch only. |
| **IME** | controls/host/input.rs (IMM32 composition), office documents platform/ime.rs (`ImmSetCompositionWindow`, `ImmSetCandidateWindow`, hidden system caret) | No TSF. `InputEvent::Composition { text, caret }` is portable. |
| **DPI** | controls 52/5, ui 4/1, views 5/1 | Per-monitor V2, `WM_DPICHANGED`, `AdjustWindowRectExForDpi`, `GetSystemMetricsForDpi`. Everything above the host is in DIP. |
| **Clipboard** | controls/host/input.rs (text), views 2/1; office: **6 apps** have `platform/clipboard.rs` (documents, data, diagrams, presentations, projects, spreadsheets) | Documents: private format `Kubuno.Documents.Blocks` + CF_HTML + CF_UNICODETEXT out; + PNG / CF_DIB / CF_HDROP in. |
| **Drag and drop** | controls/host/dnd.rs (OLE `IDropTarget`/`IDropSource`, 865 lines), views/src/dnd.rs, component/control.rs | `InputEvent::FilesDropped`, `do_drag_drop`. |
| **Cursors** | controls 25/2, ui 8/2 | `host::Cursor` enum (portable), `LoadCursorW` behind it. `host::set_cursor` used 65 times. |
| **Timers / wake-ups** | controls 10/1, ui 11/2, views 3/2 | `SetTimer` behind `request_repaint_after` (96 uses), `request_wake_after`, `UiWaker` (`PostMessage(WM_KUBUNO_WAKE)`). |
| **Accessibility** | controls/host/access.rs (`accesskit` 0.25 + `accesskit_windows` 0.35), ui/splash | Tree built portably with AccessKit; only the adapter is Windows. `host::access` used 67 times. |
| **File dialogs / shell** | kubuno-desktop/src/file_dialog.rs (IFileDialog over COM), shell 5/2, header-data 3/1 | `OpenFileDialog`, `SaveFileDialog`, `FolderBrowserDialog`, synchronous `show_dialog()`. |
| **Printing** | print 53/6, views 43/7, kubuno-desktop 10/4, shell 18/2 | D2D print control -> XPS print job, winspool (printers, DEVMODE), comdlg32 print/page-setup dialogs. Preview is already Kubuno-drawn. |
| **Registry / settings** | app-controls 8/1 (theme detection), shell 9/3, ui 4/1, app-storage-components 5/1 | `common/kubuno-desktop-app-storage` already has per-OS backends; the Windows Registry component needs a file-backed equivalent. |
| **Single instance** | `common/kubuno-desktop-single-instance` (portable already), chat platform/protocol.rs (`CreateMutexW`, `FindWindowW`, `WM_COPYDATA`) | Chat's hand-off should move to the common crate. |
| **Notifications / tray** | kubuno-desktop/src/notify_icon.rs (17), shell/platform/tray.rs (13) | `Shell_NotifyIconW`, hidden window. |
| **DWM / chrome** | controls 199/8 | `WM_NCCALCSIZE`/`WM_NCHITTEST` custom chrome, DWM caption colour, corner preference, Mica. |
| **System visuals** | 95 call sites in 14 files (`GetSysColor`, `GetSystemMetrics*`, `SystemParametersInfo*`, `OpenThemeData`, `DrawThemeBackground`) | Section 2.5. |
| **Theme detection** | app-controls/themes/mod.rs | Accent from the DWM registry values, light/dark from `AppsUseLightTheme`. |
| Dates | views/src/clock.rs, calendar, maps, documents platform (`GetLocalTime`, `GetDateFormatEx`) | Replace with `chrono` + `icu`-style formatting already present in the tree (`chrono` with `unstable-locales` is a workspace dependency). |

### 2.4 The `Canvas` boundary

`kubuno-drive-desktop-app-controls/src/canvas.rs` (312 lines) defines the object-safe trait every control paints
through. Its 28 methods:

| Group | Methods |
|---|---|
| Ambient | `theme() -> &Theme`, `formats() -> &TextFormats`, `scale() -> f32` |
| Fill / stroke | `fill_rounded`, `fill_top_rounded`, `fill_triangle`*, `stroke_arc`*, `stroke_rounded`, `stroke_rounded_w` |
| Text | `text(text, rect, &IDWriteTextFormat, &D2D1_COLOR_F, centered)`, `text_aligned(.., DWRITE_TEXT_ALIGNMENT)`, `text_ellipsis`, `text_ellipsis_center`, `measure(text, &IDWriteTextFormat) -> f32` |
| Images | `image(&ID2D1Bitmap1, rect, size)`, `image_alpha` |
| Vector icons | `vector_icon(name, rect, size, color)`, `vector_icon_layered(name, rect, size, fg, accent)` |
| Effects | `draw_card_shadow`, `draw_shadow(rect, radius, layers, colour)`, `erase_rounded` |
| Clips | `push_clip`, `pop_clip`, `push_clip_rounded`, `pop_clip_rounded` |
| Scrolling | `push_offset`*, `pop_offset`*, `begin_extent`*, `end_extent`* |
| Background stack | `current_bg`*, `push_bg`*, `pop_bg`* |
| Escape hatches | `graphics_renderer() -> Option<&Renderer>`*, `note_drawn`* |

(* = provided default.)

`ControlCanvas: Canvas` (`kubuno-desktop-controls/src/control.rs:339`) adds `visuals() -> &Visuals` (system
colours/metrics/fonts), `renderer() -> Option<&Renderer>`, `fill_rect`, `stroke_rect`, `draw_edge` (WinForms 3-D
borders), `draw_theme_part(class, part, state, rect, background) -> bool` (UxTheme) and
`draw_bitmap(&ID2D1Bitmap1, dest, alpha)`.

**Leaked platform types** in the boundary:

| Type | Where it appears | Portable replacement |
|---|---|---|
| `D2D1_COLOR_F` (`{r,g,b,a: f32}`) | every colour parameter, `Theme` fields, constants | `gfx::Color { r, g, b, a }` (same field names and layout) |
| `IDWriteTextFormat` | `text*`, `measure`, all 25 `TextFormats` fields | `gfx::TextFormat` (family, size, weight, style, wrapping, direction) with a backend cache |
| `DWRITE_TEXT_ALIGNMENT` | `text_aligned` | `gfx::TextAlign { Leading, Center, Trailing, Justified }` |
| `ID2D1Bitmap1` | `image*`, `draw_bitmap`, `Images` | `gfx::Image` (premultiplied RGBA + id, backend-uploaded on demand) |
| `Renderer` (D3D11/DXGI/D2D/DComp) | `graphics_renderer()`, `renderer()` | removed from the trait; the needs it served move into Canvas v2 (transforms, opacity layers, paths, rich text runs) |
| `ID2D1PathGeometry` | `IconLayer` (vector icons) | `kurbo::BezPath` (icons are SVG path strings already) |

**Implementors**: `host::Painter` (controls, the real one), `StyledCanvas<C>` (a restyling wrapper),
`ui::graphics::Graphics` (WinForms `Graphics` over a canvas), `ui::graphics::testing::RecordingCanvas` (tests),
plus the apps' own `Painter`s (office documents `platform/painter.rs`, presentations `platform/d2d.rs`, diagrams
and whiteboard `platform/surface.rs`; chat has a near-identical copy).

**How much painting goes through the trait**: 1,019 `&dyn Canvas` and 195 `&dyn ControlCanvas` uses in
`core/desktop`. Bypasses that reach the device directly:

- `.d2d_context` / `.dwrite` / `.d2d_factory` / `graphics_renderer()` / `.renderer()`: 36 files with at least one
  use (top: `controls/styled.rs` 12, `controls/host/painter.rs` 10, office `documents/platform/painter.rs` 10,
  `app-controls/renderer.rs` 8, `ui/graphics/d2d.rs` 7, office `diagrams/platform/surface.rs` 6,
  `presentations/controls/slide_show.rs` 5, `print/engine.rs` 5, ...).
- Direct COM calls (`Fill*`, `Draw*`, `Create*`, `Push*`, `SetTransform`, `GetMetrics`, figure building...):
  framework **~266 call sites in 21 files** (top: `ui/graphics/d2d.rs` 57, `controls/host/painter.rs` 53,
  `ui/splash/art.rs` 32, `controls/icon_image.rs` 25, `app-controls/renderer.rs` 23, `print/engine.rs` 19;
  1-2 each in ribbon.rs, dock.rs, richtext.rs, styled.rs, toolstrip.rs, containers.rs), office apps **~183 in 11
  files** (documents 54 in 3, presentations 64 in 4, diagrams 34 in 2, whiteboard 27 in 1, spreadsheets 4 in 1).
- Apps paint their document bodies with raw Direct2D/DirectWrite *by design*: Documents'
  `platform/painter.rs` states "The DOCUMENT BODY does not go through `Canvas`" (multi-style runs, transforms,
  opacity, dashed lines, rotated bitmaps, leaning caret). These needs are what Canvas v2 must offer (4.3).

**Already a portable intermediate representation**: `kubuno_desktop_ui::graphics::display::{Op, DisplayList}`
(`Fill`, `Stroke`, `Text`, `Image`, `Icon`, `Clear`, `Canvas(CanvasCall)`) records every `Graphics` call with its
state (transform, clips, hints). It is the natural basis for damage tracking, printing and tests.

### 2.5 Text, fonts and system visuals today

- `Renderer::create_text_formats_styled` builds 25 formats from **system** families: *Segoe UI Variable
  Small/Text/Display* (UI text, weights 400/500/600) and *Segoe Fluent Icons* (6 icon sizes), locale `fr-FR`, no
  wrapping except `caption_wrap`/`body_wrap` (emergency break). A user font override replaces the UI family. The
  literal `"Segoe UI"` appears 78 times in 29 framework files (fonts named in `Graphics` calls, defaults).
- Segoe Fluent Icons glyphs are used in only **16 places in 7 files** (caption buttons, chevrons); every other icon
  is a vector path (Files' ThemedIcon paths, Lucide ISC, module logos) in `app-controls/assets/*.txt`.
- Text rendering: default Direct2D text antialiasing on a premultiplied composition swap chain (grayscale in
  practice), natural measuring mode; the `Graphics` layer exposes WinForms `TextRenderingHint` (aliased /
  grayscale / ClearType).
- Documents measures with DirectWrite behind the portable `kubuno_office_docs_core::measure::Measure` trait (advance
  width of a token + ascent/descent); the engine does its own line breaking, identical to the web's
  `canvas-engine.ts`. Default document family: **Arial**; others named in the core: Times New Roman, Courier New,
  Georgia.
- `kubuno-desktop-controls/src/system.rs`: the WinForms replicas read **live** `GetSysColor` colours,
  `GetSystemMetricsForDpi` metrics and the message font from `SPI_GETNONCLIENTMETRICS`, by design ("never written
  down here"), and `theme.rs` renders real UxTheme parts (BUTTON, EDIT, COMBOBOX, LISTVIEW, TREEVIEW, HEADER,
  SCROLLBAR, SPIN, TRACKBAR, TAB, PROGRESS, TOOLBAR, MENU, STATUS, DATEPICKER, MONTHCAL) into a DIB, with a classic
  `DrawEdge` fallback. On a non-Windows system that fallback would give a Windows 95 look: parity needs a frozen
  Windows 11 snapshot of those visuals (4.7).

### 2.6 The host layer: what a portable Window/EventLoop must cover

`kubuno-desktop-controls/src/host` is an immediate-mode host: on every frame it calls the page's paint closure with
a `Frame` (size, pointer, buttons latched per frame, wheel in notches, modifiers, click count, focus, DPI scale,
client origin and monitor work area in screen DIP, chrome height) and a `&dyn ControlCanvas`; input that does not
fit in `Frame` is queued per frame (`events()`, `take_key`, `take_text`, `consume`). Its public API is a small set of
free functions; usage counts over the framework and apps:

`request_repaint_after` 96, `take_key` 89, `vk` 83 (module), `popup` 78, `now_ms` 71, `access` 67, `set_cursor` 65,
`consume` 35, `claim_wheel` 19, `overlay` 17, `dnd` 17, `set_clipboard_text` 14, `form` 11, `events` 11,
`on_message` 10 (+25 `on_message(` method calls), `main_window` 10, `clipboard_text` 10, `key_pressed` 9,
`take_text` 8, `request_wake_after` 7, `quit` 6, `set_zoom` 6, `screen_geometry` 5, `run*` 13, `ui_waker` 4, ...

Messages handled (63): creation/destruction, `WM_PAINT`/`WM_ERASEBKGND`, sizing and move loop
(`WM_SIZE`, `WM_GETMINMAXINFO`, `WM_ENTERSIZEMOVE`/`EXITSIZEMOVE`), DPI (`WM_DPICHANGED`, `_AFTERPARENT`),
non-client (`WM_NCCALCSIZE`, `WM_NCHITTEST`, `WM_NC*BUTTON*`, `WM_NCMOUSEMOVE/LEAVE`), activation/focus, mouse
(L/M/R buttons, double click, move, leave, wheel, horizontal wheel, capture), keyboard (`WM_KEYDOWN/UP`,
`WM_SYSKEY*`, `WM_CHAR`, `WM_SYSCHAR`), IME (`WM_IME_COMPOSITION`, `WM_IME_ENDCOMPOSITION`), `WM_SETCURSOR`,
`WM_TIMER`, `WM_DROPFILES`, `WM_GETOBJECT` (UIA), theme/settings changes, session end, `WM_SYSCOMMAND`, private
`WM_KUBUNO_*` (wake, resize page, tab out, drag, key mods).

A portable host must therefore provide:

| Capability | Today (Win32) | Notes for the portable design |
|---|---|---|
| Top-level windows, several per UI thread | `window_tls` swaps per-window thread-local state | Keep the model; one UI thread = the main thread on macOS. |
| **Nested modal loops** | `run_boxed` `Role::Nested`: `ShowDialog` returns synchronously; owner keeps its last frame (`render()` defers while `rendering`) | 45 `.show_dialog(` + 18 `ShowDialog` + `message_box` call sites in framework and apps. Code-behind relies on it. |
| Modeless / owned windows | `open_window`, `HostOptions::owner`, `modal` disables others | Wayland `xdg_toplevel.set_parent`, X11 `WM_TRANSIENT_FOR`, macOS `addChildWindow`/sheets. |
| **Popups and overlays beyond the window** | `host::popup`/`overlay`: separate top-level windows placed in screen DIP against `Frame::screen_area` | Wayland has no global coordinates: needs `xdg_popup` + positioner; X11 override-redirect; macOS borderless `NSPanel`. |
| Custom chrome | `Chrome::Custom`/`Kubuno`: page-declared title bar drives `WM_NCHITTEST` (drag band, holes, caption buttons, resize borders) | Client-side decorations: interactive move/resize requests per OS, window menu, maximise on double click, rounded corners with transparency. |
| DWM extras | caption colour, corner preference, Mica | Windows only; solid fallback elsewhere. |
| Input | mouse with capture, wheel (notches, precision), keyboard VK + text + modifiers, double/triple click from system settings | Map keysyms / macOS key codes to `vk`; system double-click time/distance per OS. |
| IME | composition string + caret, candidate window position | Wayland text-input-v3, X11 XIM (or IBus/Fcitx via D-Bus), macOS `NSTextInputClient`. |
| DPI | per-monitor V2, DIP everywhere | Wayland `fractional-scale-v1` + viewporter, X11 Xft.dpi/XSETTINGS (+ RandR), macOS backing scale. |
| Timers, wake-ups from other threads | `SetTimer`, `PostMessage` | calloop timers + ping, `CFRunLoopTimer` + `dispatch_async(main)`. |
| Cursors | `Cursor` enum -> `LoadCursorW` | Wayland `cursor-shape-v1` (fallback: cursor theme), X11 Xcursor, `NSCursor`. |
| Clipboard text | `OpenClipboard` | See services (4.9). |
| Drop target and drag source | OLE | Wayland `wl_data_device`, X11 XDND, macOS `NSDraggingDestination/Source`. |
| Accessibility | AccessKit + `accesskit_windows` on `WM_GETOBJECT` | `accesskit_unix` (AT-SPI, X11 and Wayland), `accesskit_macos`. |
| Close protocol | `CloseRequested`, `defer_close`, session end | `xdg_toplevel.close`, `WM_DELETE_WINDOW`, `windowShouldClose:` / `applicationShouldTerminate:`. |
| Diagnostics, crash dialog | debugger output / `%LOCALAPPDATA%` log | Per-OS log dir (already in app-storage paths). |
| Embedding into a foreign window | `HostOptions::parent` (Visual Studio designer) | Windows only; unchanged. |
| Raw message hooks | `on_message`, `MessageArgs { hwnd, msg, wparam, lparam }`, `main_window() -> HWND` | Not portable: 10 + 25 uses; replace by typed services (single-instance hand-off, tray callbacks) and gate the rest `cfg(windows)`. |

### 2.7 What is already portable

- **All of `desktop/common/`** (19 crates, ~41.8k lines): accounts and broker, secrets, single instance, storage
  paths and settings backends, sync daemon and engine, API client, `.kbview` syntax/model/meta/macros, resources and
  data models/macros, web views compiler core, drive shared data.
- **The `.kbview` language** (grammar, model, metadata, codegen macros) and the views runtime logic: 50k of the 57.6k
  `kubuno-desktop-views` lines contain no Windows reference.
- **The input model** (`InputEvent`, `vk` codes as plain values, `Modifiers`, `Frame`), the cursor enum, the
  accessibility tree (AccessKit), the dock layout (JSON), the theme tokens, layout engines (`layout_panels.rs`,
  Dock/Anchor/Flow), every state machine of the widgets, caret/selection logic (prefix measurement).
- **The vector icon data** (SVG path strings, Lucide ISC, Files MIT).
- **Module cores**: `kubuno-office-docs-core` (Documents' layout engine behind `Measure`) and the other
  `kubuno-*-core` crates; the office `common/` crates have 0-1 Windows references.
- **The other module apps** are thin: calendar (6.4k lines) and maps (2.5k) use Windows only for `GetLocalTime`;
  chat (2.7k) only for its single-instance hand-off. The heavy exception is the drive explorer
  (`drive/desktop/windows/kubuno-drive-desktop-windows`: 312 files, 37.9k lines, 96 files with Windows calls:
  shell icons, Explorer integration, cloud files), which should be ported last.

### 2.8 Kubuno Documents in detail (`office/desktop/windows/kubuno-office-documents`, 26 `.rs`, 7.2k lines, 4 `.kbview`)

| Part | Lines | Windows dependency | Portable plan |
|---|---:|---|---|
| views/document_window.{kbview,rs}, link/note/review dialogs, backstage | ~2,800 | `platform::today*`, `short_date` (dates) | unchanged code-behind; dates via a portable `platform` module |
| controls/page_canvas.rs | 1,490 | `Painter`, `renderer().dwrite` as a cache key, `owner_window() -> HWND`, clipboard, IME, images | Canvas v2 + portable services |
| controls/ruler/* | 1,321 | one colour conversion | types only |
| doc/fonts.rs | 206 | DirectWrite `Measure` implementation | `Measure` over the portable text engine (harfrust shaping, same bundled fonts) |
| doc/paint.rs | 463 | `D2D1_COLOR_F` constants, painter | types only |
| platform/painter.rs | 756 | the raw Direct2D painter (41 COM calls) | deleted: Canvas v2 offers its primitives |
| platform/clipboard.rs | 231 | multi-format Win32 clipboard | portable clipboard service with custom formats |
| platform/ime.rs | 121 | IMM32 composition/candidate window, hidden system caret | `host::set_ime_cursor_area(rect)` |
| platform/images.rs | 168 | WIC decode + re-encode | `image` crate (PNG/JPEG/GIF/WebP/BMP) |
| platform/mod.rs | 88 | `GetDateFormatEx` | portable date formatting |

The `linux/` and `macos/` entry points of the office workspace exist (11 lines each) and run the common app with the
portable defaults. Once the framework is portable, the whole `windows/kubuno-office-documents` crate can move to
`common/` and the per-OS crates shrink to entry points.

---

## 3. Reuse: the mobile renderer (`core/mobile/common/kubuno-mobile-render`, ~3k lines)

What it provides (2026-10-15 state, after `vello` was **removed**):

- **taffy 0.6** flexbox layout of a `.kbview` element tree parsed with the shared grammar
  (`kubuno-desktop-views-syntax`), with its own mapping of `Stack`/`Dock`/`ScrollArea`/absolute layout to CSS flex.
- **tiny-skia 0.11** CPU rasterisation: rounded rects, strokes, image cover/transform, soft shadows (silhouette + 3
  box blurs + opacity), clip masks.
- **skrifa 0.22** glyph outlines and metrics, drawn as tiny-skia paths.
- **wgpu 0.20** used only to present the CPU pixmap with a full-screen textured quad (no compute shaders, so it runs
  on the iOS Simulator and any GPU).
- Text input state for fields (`text_input.rs`), hit testing, host controls (`HostControl`, e.g. Maps' `MapView`),
  a UI task queue and waker, Lucide icon paths (109 icons), JPEG decoding.
- The iOS shell drives it with **winit 0.30** + wgpu/Metal.

Its lessons are directly relevant: `vello` 0.2 was dropped because it had no blur and its indirect compute dispatch
does not run on the iOS Simulator; the CPU raster + simple present path proved robust on Android, iPhone and the
simulator, at 10-45 ms per full screen in a release build.

What it does **not** provide, and why it cannot be the desktop renderer as is:

| Need of the desktop | Mobile renderer today |
|---|---|
| Shaping (kerning, ligatures, complex scripts), bidi | per-`char` cmap lookup, advance sum; no kerning, no bidi |
| Font fallback (emoji, CJK, symbols) | missing glyphs are skipped |
| Weights | regular + optional bold file, faux bold by stroking |
| Hinting / glyph cache | unhinted outlines re-filled every frame, no cache |
| The desktop `Canvas` contract | its own `HostCanvas`, not `Canvas` |
| The desktop layout model | taffy flex, whereas desktop views use the WinForms-style Dock/Anchor/Flow engines of `kubuno-desktop-controls`/`-ui` (pixel parity with Windows demands the *same* layout code, not a re-interpretation) |
| Incremental repaint | whole view re-rasterised when it changes |

**Recommendation for sharing.** Do not port the desktop onto the mobile renderer; instead extract a common
**raster + text core** used by both: `kubuno-render-core` (portable `gfx` types, tiny-skia painter primitives
including the shadow blur, image decode, SVG-path icons, glyph cache, the parley-based text engine). The desktop
`Canvas` backend and the mobile `view.rs` painter both sit on it. Mobile then gains shaping, bidi, fallback and
weights for free, and the two renderers stop diverging. The winit + wgpu present path of the iOS shell remains a
valid presenter option for the desktop spike.

---

## 4. Design

### 4.1 Principles

1. **Same pixels = same code + same fonts + same scale.** Parity is engineered by running one rasteriser and one
   text engine everywhere, not by tuning several to look alike.
2. **The apps do not change.** `.kbview` files and code-behind compile unchanged; the migration happens below the
   `kubuno-desktop` facade. Where code-behind touches Win32 directly (10 `on_message`/`HWND` sites, Documents'
   `owner_window`, chat's `WM_COPYDATA`), a portable service replaces it.
3. **Windows never breaks.** Every step is shippable on Windows; Direct2D stays available as a backend until the
   portable one has proven itself.
4. **Linux looks the same on every desktop**: Kubuno draws everything inside its windows including the title bar;
   nothing depends on GTK/Qt themes.
5. **Pure Rust, permissive licences**, no WebView, no Tauri/wry/tao, no process spawning.

### 4.2 Target architecture

```
                 apps (.kbview + code-behind)   - unchanged
                               |
 kubuno-desktop (facade) - Application, forms, dialogs, resources, storage, printing, data
                               |
 kubuno-desktop-views (.kbview runtime)   kubuno-desktop-ui (design system, Graphics)
                               |
 kubuno-desktop-controls (control model, WinForms replicas, ControlCanvas, Visuals)
                               |
 kubuno-desktop-host  - the immediate-mode host (Frame, input queue, popups, title bar,
                        modal stack, window_tls), written ONCE against the platform trait
          |                                       |
 kubuno-desktop-platform (trait)            kubuno-desktop-canvas (Canvas v2, portable types)
   win32 | wayland | x11 | appkit              |                         |
   (windows + clipboard + IME + DnD +     kubuno-render-core          d2d backend
    cursors + timers + a11y adapters)     (tiny-skia + parley +       (Windows, reference/
          |                                skrifa, glyph cache,        fallback during
          |                                tile damage)                transition)
          +---------- presenter per OS: DXGI+DComp | wl_shm | MIT-SHM | CALayer/IOSurface
 services: clipboard, file dialogs, printing (PDF+IPP), notifications/tray, theme/accent, dates
```

Crate moves: `kubuno-drive-desktop-app-controls`, `-controls`, `-ui`, `-views`, `-print`, `-resources`,
`kubuno-desktop`, `-data`, `-shell-controls`, `-header-data`, `-views-ls`, `-app-storage-components` move to
`common/`; `windows/` keeps the Win32 platform backend, the Direct2D backend, the Windows shell face and the
Windows-only extras (Mica, DWM tints, VS embedding, sync root registration). `linux/` and `macos/` get their
platform backends.

### 4.3 Portable graphics types and Canvas v2

New crate `common/kubuno-desktop-gfx` (or the `gfx` module of `kubuno-render-core`):

- `Color { r, g, b, a: f32 }` - **same field names and layout as `D2D1_COLOR_F`**, so the 749 + 103 + 92 literal
  constructions `D2D1_COLOR_F { r, g, b, a }` become `Color { r, g, b, a }` by a mechanical rename.
- `Rect`, `Point`, `Size`, `Affine` (2x3, `kurbo::Affine`), `Path` (`kurbo::BezPath`), `TextAlign`,
  `TextFormat` (a value: family list, size, weight, style, stretch, wrapping, trimming, reading direction, locale;
  hashed into the backend's cache), `Image` (shared premultiplied RGBA8 pixels + generation id), `Brush` (solid,
  linear, radial), `Pen` (width, dash, caps, joins).

Migration without a flag day (M1):

1. On Windows, `pub type Color = D2D1_COLOR_F;` is **not** used; instead `Color` is its own struct with `From`
   conversions both ways, and the D2D backend converts at its boundary (cost: one struct copy). A temporary alias
   module `compat` (`pub use Color as D2D1_COLOR_F;` re-export inside the framework only) lets the rename proceed
   crate by crate while everything compiles.
2. `TextFormats` fields become `TextFormat` values; the 3 private DWrite factories (ribbon, dock, richtext) go away.
3. `ID2D1Bitmap1` users receive `Image`; the D2D backend uploads and caches by id.
4. `graphics_renderer()` / `renderer()` are replaced by Canvas v2 capabilities, after which the escape hatches are
   removed (apps that still need raw Direct2D keep it under `cfg(windows)` only temporarily).

**Canvas v2** keeps every current method (same names, portable types) and absorbs what apps currently do with the
raw device, so the office apps' own painters disappear:

- `push_transform(Affine)` / `pop_transform` (today the D2D context transform, used by page canvases, slide
  canvases, rulers);
- `push_layer(opacity, clip: Option<Path>)` / `pop_layer`;
- `fill_path` / `stroke_path` with `Brush` and `Pen` (dash, caps, joins);
- `draw_image(image, dest, src, opacity, transform)` (rotated bitmaps);
- `draw_text_layout(&TextLayout, origin, brush)` where `TextLayout` is a shaped, multi-run paragraph built by the
  text engine (Documents' body runs, rich text);
- `measure_text(&str, &TextFormat) -> TextMetrics` (advance, ascent, descent, line gap) - a superset of `measure`.

`ControlCanvas::draw_theme_part` and `visuals()` stay, but are served from the frozen visuals table on non-Windows
systems (4.7). `kubuno_desktop_ui::graphics::Graphics` keeps its WinForms API and its display list; its D2D executor
becomes one executor among two (`graphics/d2d.rs` and a new `graphics/raster.rs`), the fallback executor stays for
test doubles.

### 4.4 Rendering backend: options and decision

| Option | Pixel parity Win/Linux/macOS | Performance | Effort | Risks |
|---|---|---|---|---|
| **A. One CPU raster backend everywhere (tiny-skia + own glyph cache), Windows included** | **By construction** (same code, fonts, scale); bit-exact per architecture | Full-frame CPU raster; needs tile damage and glyph caching; fine for UI, to be measured for scrolling documents at 4K | Medium: Canvas v2 + text engine + 4 small presenters | Text look changes on Windows (DirectWrite -> our rasteriser); CPU cost at very high resolutions |
| B. Keep Direct2D on Windows, portable backend on Linux/macOS | Layout parity possible (same fonts, unhinted advances), **pixel parity impossible** (different rasteriser, gamma, hinting, ClearType) | Best on Windows (GPU) | Medium (same as A minus the Windows switch) + permanent double maintenance and double testing | Two rendering truths forever; every visual fix tested twice |
| C. vello on wgpu (GPU compute) everywhere | Good but GPU/driver dependent anti-aliasing differences; needs a CPU fallback (VMs, RDP, old GPUs) | Excellent | High; API churn | Already rejected on mobile (no blur in 0.2, indirect dispatch unsupported on some Metal targets); compute shader support varies |
| D. Skia via `skia-safe` everywhere | By construction on its CPU raster; GPU optional | Excellent, mature (Chrome's engine) | Medium; C++ toolchain or prebuilt binary download at build time, +15-25 MB per statically linked app, slow builds | Supply chain of prebuilt binaries, build complexity in offline CI, very large dependency for 10+ apps each linking statically |

**Decision: A.** Reasons: it is the only option where "identical pixels" is a property of the design rather than a
tuning target; it is pure Rust with permissive licences; it reuses what the mobile renderer validated on real
devices (tiny-skia + skrifa + simple present); it runs everywhere including VMs and remote sessions; and its cost
is controllable with damage tracking. The rasteriser sits behind an internal `RasterBackend` trait so a GPU path
(vello_cpu / vello_hybrid / vello when mature, or a Skia backend) can be added later without touching `Canvas`;
any GPU backend would then be validated against the CPU reference.

Performance design (the host repaints the whole window every frame today, `InvalidateRect(None)` + flip-discard):

- Record each frame as a display list (Canvas v2 calls are recorded, cheap), split into 128x128 or 256x256 device
  pixel tiles, hash the ops touching each tile, **re-rasterise only tiles whose hash changed**, and in parallel
  across tiles (rayon). Present only damaged regions where the presenter supports it (wl_shm damage, partial
  `XShmPutImage`, `IDXGISwapChain1::Present1` dirty rects).
- Glyph cache: coverage masks keyed by (font id, glyph id, size in 1/64 px, subpixel x offset quantised to 1/4 px).
- Shadow cache: blurred silhouettes keyed by (size, radius, layers, scale).
- Image cache: resampled images keyed by (image id, destination size).
- Budget to verify in S1/M2: <= 8 ms per frame for a gallery page at 2560x1600, <= 16 ms while scrolling a
  Documents page at 3840x2160 on the .100 machine.

Presenters (each a few hundred lines):

| OS | Presenter | Notes |
|---|---|---|
| Windows | upload the CPU buffer into the existing DXGI composition swap chain (staging texture + `CopySubresourceRegion`), keep DirectComposition | keeps transparency, Mica and the current window plumbing |
| Wayland | `wl_shm` ARGB8888 premultiplied, double-buffered pool, `wl_surface.damage_buffer`, `wp_viewporter` for fractional scale | always composited, so rounded corners and transparency work |
| X11 | 32-bit ARGB visual + MIT-SHM `PutImage` (plain `PutImage` fallback) | without a compositor: opaque, square corners (defined fallback) |
| macOS | `CALayer` backed by an `IOSurface` (or `CGImage`) with premultiplied BGRA, `contentsScale` = backing scale | alternatively a CAMetalLayer blit through wgpu (the iOS path) |

### 4.5 Text stack

Requirements: shaping with kerning and ligatures, complex scripts, bidi (the framework has `right_to_left`), line
breaking for wrapped labels and rich text, ellipsis trimming, font fallback chains (emoji, CJK, symbols), weights
400/500/600/700 and italics from real font files, precise measurement (Documents' `Measure` must return the advances
the web's canvas returns), cursor/selection geometry (today by prefix measurement; a real cluster-aware
hit-test is better for complex scripts), and deterministic rasterisation.

| Candidate | Licence | Fit |
|---|---|---|
| **parley** (+ **fontique** font collection/fallback, **harfrust** shaping, **skrifa** outlines and hinting, ICU4X segmentation) | Apache-2.0 OR MIT (harfrust: MIT) | Layout, bidi, line breaking, alignment, cluster hit-testing, cursor and selection geometry, editor helpers; same fontations stack as the mobile renderer (skrifa); rasterisation is left to us (tiny-skia), which is what parity needs. 0.x API: pin and wrap. |
| cosmic-text (rustybuzz/harfrust, fontdb, swash) | MIT OR Apache-2.0 | Mature batteries (buffer, editor, fallback); used by the COSMIC desktop and iced. Good fallback if parley's maturity disappoints. |
| swash (shaping + scaling) | Apache-2.0 OR MIT | Lower level; parley already covers its role. |
| HarfBuzz/ICU via Skia | MIT/BSD (C++) | Only with option D. |

**Decision: parley + fontique + harfrust + skrifa**, wrapped behind a `TextEngine` trait owned by Kubuno
(`shape_line`, `layout_paragraph`, `measure`, `hit_test`, `caret_rect`, `selection_rects`) so the engine can be
swapped. fontique is configured with **bundled fonts only** (system font enumeration disabled for UI text) so the
fallback chain is identical everywhere. Rasterisation: skrifa outlines (unhinted, or skrifa's autohinter if the
owner prefers crisper small text on Windows-like screens; the same choice applies on every OS) filled by tiny-skia
into the glyph cache, with a gamma/contrast curve tuned once to approximate DirectWrite's grayscale look.

Side benefit: harfrust is a HarfBuzz port, the shaper Chrome uses, so Documents' token widths will match the web
client's `measureText` better than DirectWrite does today.

Colour emoji: COLRv1 painting through skrifa's colour-glyph API into tiny-skia (gradients, clips) or the CBDT bitmap
version of Noto Color Emoji as a first step.

### 4.6 Fonts and icons

Segoe UI Variable, Segoe Fluent Icons, Arial, Times New Roman, Courier New, Georgia, Calibri and Cambria are
Microsoft/Monotype fonts licensed with Windows: they **cannot be shipped** to Linux or macOS. Pixel parity therefore
requires an open font set **used on all three systems, Windows included**. Proposed set (all SIL OFL 1.1 unless
stated; OFL fonts may be bundled with AGPL software):

| Role | Today | Proposed bundled font | Why |
|---|---|---|---|
| UI text | Segoe UI Variable (system) | **Owner decision D1**: *Selawik* (Microsoft's open, Segoe UI metric-compatible font: least visible change), or *Plus Jakarta Sans* (the web's font: desktop = web), or *Inter* | one family, 4 weights + italics |
| UI icons (16 glyph uses) | Segoe Fluent Icons | vector paths (Fluent UI System Icons, MIT, or Lucide, ISC) | already the pattern for every other icon |
| Document default (Arial) | Arial | Liberation Sans | metric-compatible: identical advances, same pagination |
| Times New Roman | system | Liberation Serif | metric-compatible |
| Courier New | system | Liberation Mono | metric-compatible |
| Georgia | system | Gelasio | metric-compatible |
| Calibri / Cambria (Word documents) | system | Carlito (OFL) / Caladea (Apache-2.0) | metric-compatible |
| Fallback | DirectWrite system fallback | Noto Sans (+ Arabic, Hebrew, Devanagari...), Noto Sans CJK subset, Noto Color Emoji | defined, identical chain |

Delivery (**owner decision D7**): the full set with CJK is tens of megabytes; since every app links statically and
Kubuno Desktop is mandatory on every PC (`BUILD.md`), install the fonts **once** with Kubuno Desktop into a shared
per-OS directory (e.g. `%ProgramData%\Kubuno\fonts`, `/usr/share/kubuno/fonts`, `/Library/Application
Support/Kubuno/fonts`), with the UI family and Liberation Sans also embedded in each app (~2 MB) so an app still
renders if the shared set is missing. Fonts are loaded from memory (fontique in-memory sources), never registered
system-wide.

This **reverses two recorded decisions** and must be confirmed: "desktop keeps the system font (Segoe UI Variable)"
(2026-09-30) and "on Linux the system font is still followed" (2026-10-07). With the system font, parity can only be
layout-level, not pixel-level.

### 4.7 System visuals of the WinForms replicas

The replicas in `kubuno-desktop-controls` (buttons, text boxes, lists, tool strips...) intentionally paint with the
live Windows system colours, metrics, message font and UxTheme parts. For Linux/macOS parity:

1. A Windows tool (`kubuno-desktop-visuals-dump`) records, on a reference Windows 11 machine, `GetSysColor` for every
   `COLOR_*` used, `GetSystemMetricsForDpi` at 96/120/144/168/192 DPI, the `NONCLIENTMETRICS` fonts, light and dark,
   into a generated Rust table (`visuals_win11.rs`).
2. The 16 UxTheme classes used are re-drawn as **vector recipes** (rounded rects, gradients, glyph paths) checked
   against real UxTheme renders on Windows at each DPI; the recipes are drawn through Canvas v2 (Microsoft's theme
   bitmaps are not copied).
3. `Visuals::current()` returns the live values on Windows by default and the frozen table elsewhere; a
   `KUBUNO_PARITY=1` switch (and the parity tests) force the frozen table on Windows too.
4. The WinForms "system font" (Segoe UI 9 pt) maps to the bundled UI family at the same size.

### 4.8 Windowing and the platform layer

#### winit evaluated

winit 0.30 (already used by the iOS shell) would give, quickly: windows, keyboard layouts (xkb), IME events
(text-input-v3, XIM, NSTextInputClient), DPI, cursors, drag-move/resize requests, file drops, raw window handles,
AccessKit integration (`accesskit_winit`). It falls short on points the framework depends on:

| Framework need | winit 0.30 |
|---|---|
| Synchronous `ShowDialog` (nested modal loop inside an event handler; 45+18 call sites) | not inside winit's own callbacks; **S2 showed it works** when the platform only queues winit's events and pumps `pump_app_events` from its own re-entrant loop (Windows, X11, Wayland, macOS) |
| Menus/tooltips/popovers that overflow the window (`host::popup`, 78 uses) on Wayland | no `xdg_popup`; top-level windows cannot be positioned on Wayland |
| Owned dialogs on Wayland (`xdg_toplevel.set_parent`) | not exposed |
| Client-side shadows on Wayland (`xdg_surface.set_window_geometry`) | not exposed when decorations are off |
| Drag source (drag out of a Kubuno window) | not supported |
| Multi-format clipboard, custom formats | out of scope of winit |
| UIScene lifecycle on iOS 26+ (mobile) | missing (already a known problem of the iOS shell) |

#### Decision: an own platform layer, winit only for the first spike

`kubuno-desktop-platform` defines what the host needs (window create/configure/close, owned/modal windows, popups
with a positioner, title-bar move/resize/menu requests, present a pixel buffer with damage, events in, timers,
cross-thread wake, cursors, IME area, clipboard, DnD, accessibility adapter hook, monitors/work areas when known) and
a **re-entrant `run_until(condition)`** used both by the main loop and by nested modal loops. The host (Frame, input
queue, popups, title bar, `window_tls`, modal stack) is then written once on top of it, extracted from today's
`host/mod.rs`. Backends:

| Backend | Built on (licence) | Notes |
|---|---|---|
| Win32 | existing host code (`windows` crate) | mostly a move: the wndproc becomes the backend, the Frame/queue logic moves up |
| Wayland | smithay-client-toolkit (MIT), wayland-client/protocols (MIT), calloop (MIT), xkbcommon (MIT) | xdg-shell toplevel + **xdg_popup** with positioner and constraint adjustment, `xdg-decoration` (request client side), `fractional-scale-v1`, `viewporter`, `cursor-shape-v1`, `text-input-v3`, `wl_data_device` (clipboard and DnD), `xdg-activation`, `idle-inhibit` if needed |
| X11 | x11rb (MIT OR Apache-2.0), xkbcommon, an XIM client (`xim` crate) | override-redirect popups, `_NET_WM_MOVERESIZE` for client-side move/resize, `_GTK_FRAME_EXTENTS` for shadows, XInput2 for smooth scrolling, XSETTINGS for DPI and double-click time, XDND, selections |
| AppKit | objc2, objc2-app-kit, objc2-foundation, objc2-quartz-core (MIT / Zlib OR Apache-2.0 OR MIT) | `NSWindow` (borderless + resizable + full-size content, own caption), `NSView` subclass implementing `NSTextInputClient`, `NSPanel` popups, `NSDraggingSource/Destination`, nested modal loop with `nextEventMatchingMask:untilDate:inMode:dequeue:` |

Nested modal loops become natural: the platform callbacks only *queue* events; the Kubuno loop drains the queue,
runs frames, and a `show_dialog` simply calls `run_until(dialog_closed)` again (Wayland and X11 dispatch is
re-entrant from our loop; AppKit supports nested event loops natively). The owner window keeps its last frame, as
today.

#### Wayland and coordinates

Wayland hides global positions: `Frame::client_origin` and `Frame::work_area` cannot be known. The host reports
`client_origin = (0, 0)` and the output's logical size as `work_area` (best effort), and every `popup`/`overlay` is
created as an `xdg_popup` anchored on the requested rectangle, with flip/slide constraint adjustment; the compositor's
`configure` tells the final position, which the host feeds back so the page's hit-testing in client coordinates stays
correct. The page API does not change.

#### Client-side decorations (Linux and macOS)

Every Kubuno window already supports `Chrome::Custom` (the page draws its title bar and declares drag band, holes,
caption buttons). On Linux and macOS the host forces it:

- move: `xdg_toplevel.move` / `_NET_WM_MOVERESIZE` / `performWindowDragWithEvent:`; resize from the 8 border zones:
  `xdg_toplevel.resize` / `_NET_WM_MOVERESIZE` / AppKit resizable style mask; double click toggles maximise;
  right click opens the compositor's window menu (`xdg_toplevel.show_window_menu`) where available.
- corners: 8 DIP radius drawn by Kubuno with transparent pixels (Wayland, composited X11, macOS); square on X11
  without compositor.
- shadow: drawn by Kubuno in a transparent margin declared through `set_window_geometry` (Wayland) and
  `_GTK_FRAME_EXTENTS` (X11); `hasShadow` on macOS. Out of the parity scope (outside the client area).
- caption buttons: **owner decision D3**, revised 2026-10-19 to an EXCEPTION. macOS uses the **native window
  buttons** (the traffic lights: close/minimise/zoom) at the **left** of the title bar, with their native behaviour
  (hover reveals the glyphs and the full-screen split, the system draws and hit-tests them). Kubuno draws the rest of
  the title bar around them and leaves their area free: NO Kubuno-drawn caption buttons on macOS. The window is a
  titled `NSWindow` with `titlebarAppearsTransparent`, `titleVisibility = hidden` and a full-size content view, so the
  content extends under the title bar and the buttons stay at their native positions. On macOS the application also
  provides a **native menu bar** (`NSMenu`): the app menu (About, Settings, Hide, Quit), File, Edit, a View menu
  ("Affichage" in French), Window and Help, wired to the app's commands and localised. Windows and Linux keep
  Kubuno's own title bar and its caption buttons on the right. **Verified live on a Mac (2026-10-19):** the real
  traffic lights sit at the top-left (close/minimise/zoom at x = 9/32/55 pt, native 14x14), Kubuno draws the title
  bar around them with no caption buttons of its own, and the `Affichage` menu is present in the native menu bar (see
  5.3, "Live verification (macOS)").

#### Input mapping

- Keys: xkb keysyms and macOS `kVK_*` codes mapped to `vk` values (table generated once, unit-tested both ways);
  text from IME commits / `insertText:`; `Modifiers.meta` = Super/Command.
- **Owner decision D4**: on macOS report Command as `ctrl` (and Control as `meta`) so code-behind shortcuts
  (`Ctrl+S`) work as `Cmd+S` without change.
- Wheel: Wayland `axis_value120` / X11 XI2 smooth scrolling / macOS `scrollingDeltaY` (with `hasPreciseScrollingDeltas`)
  normalised to the host's notches (`WHEEL_NOTCH_DIP` = 100).
- Double/triple click: system interval and distance per OS (XSETTINGS `Net/DoubleClickTime`, `NSEvent.doubleClickInterval`).
- Touch and pen: not handled today on Windows either; leave for later (both OS can promote to pointer events).

#### DPI

All framework code works in DIP. Scale sources: Windows per-monitor DPI; Wayland preferred fractional scale
(buffer = round(logical x scale), mapped by viewporter); X11 Xft.dpi / XSETTINGS (GNOME on Xorg exposes one global
scale); macOS backing scale (1 or 2). Parity is tested at 1.0 and 2.0 on all three, 1.25/1.5 on Windows and Linux.

#### Threads

The UI thread must be the process main thread on macOS (AppKit). Two current behaviours need care: the splash
screen paints on **its own thread** (`kubuno-desktop-ui/src/splash`), which AppKit forbids; on macOS the splash is
drawn on the main thread before the main window is built (or as a `CALayer` updated from a background thread under
`CATransaction`, to be validated). Worker threads wake the UI with `UiWaker`, mapped to calloop's ping / an eventfd
on Linux and `dispatch_async(main_queue)` / `CFRunLoopSource` on macOS.

### 4.9 Platform services per OS

| Service | Windows (today) | Linux | macOS | Portable API |
|---|---|---|---|---|
| Clipboard | Win32 (text in host; multi-format in 6 office apps) | Wayland `wl_data_device` (through the platform backend's connection, needs the focus serial), X11 selections (CLIPBOARD/PRIMARY, INCR) | `NSPasteboard` with custom UTIs | `Clipboard::{read,write}(formats)` with text, html, png, files, custom `application/x-kubuno-*`; the office clipboards become format mappings only |
| IME | IMM32 composition + candidate placement | text-input-v3 (Wayland), XIM (X11); IBus/Fcitx through them | `NSTextInputClient` (marked text, `firstRectForCharacterRange`) | `InputEvent::Composition` (exists) + `host::set_ime_cursor_area(rect)` replacing Documents' `platform/ime.rs` |
| Drag and drop | OLE target + source | `wl_data_device` / XDND | `NSDraggingDestination` / `NSDraggingSource` | existing `host::dnd` API, files + text + custom formats |
| Accessibility | AccessKit + accesskit_windows | **accesskit_unix** (AT-SPI over D-Bus, X11 and Wayland, Orca) | **accesskit_macos** (VoiceOver) | unchanged tree (`host::access`), adapter per backend; align versions |
| File dialogs | IFileDialog | xdg-desktop-portal FileChooser over zbus (done, M5; ashpd was not needed); no drawn fallback yet: no portal answers Cancel and logs why | `NSOpenPanel` / `NSSavePanel` (modal loop) | existing `OpenFileDialog`/`SaveFileDialog`/`FolderBrowserDialog`; **owner decision D5**: native picker (like Windows' own IFileDialog) vs Kubuno-drawn picker for identical look |
| Printing | D2D print control -> XPS, winspool, comdlg32 dialogs | Kubuno-drawn print and page-setup dialogs; pages rendered through a **PDF Canvas backend** (krilla, MIT OR Apache-2.0, fonts embedded via skrifa); job submitted by **IPP to CUPS** (local socket or :631, `ipp` crate) - no process spawned | same IPP-to-CUPS path (macOS uses CUPS), or `NSPrintOperation` with the PDF | `PrintDocument` unchanged; "Save as PDF" everywhere |
| Notifications | (toasts via the shell) | `org.freedesktop.Notifications` or the portal Notification interface (zbus) | `UNUserNotificationCenter` (needs a signed bundle) | `notify(title, body, actions)` |
| Tray / NotifyIcon | `Shell_NotifyIconW` | StatusNotifierItem over D-Bus (KDE, XFCE, MATE; GNOME needs the AppIndicator extension: **D8**) | `NSStatusItem` | existing `NotifyIcon` |
| Theme and accent | registry (`AppsUseLightTheme`, DWM colour) | portal Settings `org.freedesktop.appearance` (`color-scheme`, `accent-color`) | `NSApp.effectiveAppearance`, `NSColor.controlAccentColor` | `Theme::detect()` |
| Settings / Registry component | registry | file store of `kubuno-desktop-app-storage` (already per OS) | same | storage components map "Registry" to the file store |
| Single instance | named mutex + pipe (common crate) | flock + Unix socket (done) | same (done) | move chat's `WM_COPYDATA` hand-off onto it |
| Secrets | Credential Manager | Secret Service (done) | Keychain (done) | unchanged |
| Dates / locale | `GetLocalTime`, `GetDateFormatEx` | chrono + locale data | same | `kubuno_desktop::clock`, `format_date(style)` |
| Cursors | `LoadCursorW` | cursor-shape-v1 / Xcursor theme | `NSCursor` | existing `Cursor` enum (system cursors: outside the parity scope) |

### 4.10 Licences of the proposed dependencies

All permissive and compatible with distribution under AGPL-3.0-or-later: tiny-skia (BSD-3-Clause), skrifa /
read-fonts (Apache-2.0 OR MIT), parley / fontique (Apache-2.0 OR MIT), harfrust (MIT), ICU4X (Unicode-3.0),
kurbo (Apache-2.0 OR MIT), smithay-client-toolkit (MIT), wayland-rs (MIT), calloop (MIT), x11rb (MIT OR
Apache-2.0), xkbcommon crate (MIT), objc2 family (MIT; app-kit bindings Zlib OR Apache-2.0 OR MIT), AccessKit
(MIT OR Apache-2.0), ashpd / zbus (MIT), image (MIT OR Apache-2.0), krilla (MIT OR Apache-2.0), rayon (MIT OR
Apache-2.0); fonts under SIL OFL 1.1 (Selawik, Liberation 2.x, Gelasio, Carlito, Noto) and Apache-2.0 (Caladea);
icons ISC (Lucide) / MIT (Fluent UI System Icons, Files). Exact versions are pinned at spike time; each licence is
re-checked with `cargo deny` in CI.

### 4.11 Parity test harness

- **Offscreen golden renders**: every gallery page and every `.kbview` of an app rendered headless by the portable
  backend to PNG at scales 1.0/1.5/2.0, light and dark (`--render-to-png <dir>`), on Windows, Linux and macOS CI
  runners and on .100/.23; compared byte for byte (same arch) or with the tolerance of 1.2 (cross-arch).
- **Live-window capture**: the host can dump its last presented frame (`KUBUNO_CAPTURE_FRAME=path`) so live windows
  are compared without depending on the OS screenshot tools; OS screenshots (`import`/`gnome-screenshot` on .100,
  `screencapture` on .23) are kept for the visual montage the owner reviews.
- **Direct2D comparison on Windows**: same pages through the D2D backend; per-widget bounding boxes of non-background
  pixels must match exactly, and an SSIM threshold (e.g. >= 0.98) flags regressions; a side-by-side montage is
  produced for review.
- **Scripted interaction**: a test input driver injects `InputEvent`s/`Frame`s at the host level (not OS-level), so
  hover, focus, menus and dialogs replay identically on the three systems.
- **Documents layout dump**: page count, line breaks and glyph positions dumped as JSON from the layout engine and
  compared across OS (and against the web client).

---

## 5. Plan

### 5.1 Owner decisions needed first (M0)

| Id | Decision | Recommendation |
|---|---|---|
| D1 | UI font bundled on all three OS (Windows included), replacing Segoe UI Variable | Yes; Selawik for least change, or Plus Jakarta Sans for desktop = web |
| D2 | Document fonts: bundled metric-compatible set on all OS, or installed originals when present | Bundled set everywhere (parity); originals optional per user setting later |
| D3 | macOS caption buttons | EXCEPTION (2026-10-19): native traffic lights on the LEFT + native menu bar with a View menu; Kubuno draws the rest of the bar around them. Windows/Linux keep Kubuno's buttons on the right (see 4.8). |
| D4 | macOS shortcuts | Command reported as Ctrl |
| D5 | File picker | Native picker (portal / NSOpenPanel), Kubuno-drawn fallback |
| D6 | Windows moves to the portable renderer | Yes, after M6, with Direct2D kept one release as fallback |
| D7 | Font delivery | Shared directory installed by Kubuno Desktop + small embedded core set |
| D8 | Tray on GNOME | Accept "no tray unless AppIndicator extension"; notifications still work |

**Decided by the owner on 2026-10-16:** D1 = **Selawik**, bundled on all three OS (Windows included). D2 = **the
system fonts of each OS** for documents (not a bundled metric-compatible set): document pagination may therefore
differ slightly between OS while the interface stays identical. D6 = **yes**, Windows moves to the portable renderer
at the end of the work, Direct2D kept as fallback until then. D4, D5, D7 and D8 follow the recommendations above
until the owner says otherwise.

**Revised by the owner on 2026-10-19:** D3 is an **exception** to "identical on every OS": macOS uses the native
traffic-light buttons at the left and a native menu bar (with a View menu), while Windows and Linux keep Kubuno's own
title bar and caption buttons (see 4.8). The owner's reason: a macOS application must feel native where the platform
has a strong convention (window controls and the menu bar), even though the client area stays pixel-identical.

### 5.2 Spikes

**S1 - Canvas parity spike (first, ~2-3 person-weeks).** Smallest end-to-end proof of the rendering architecture
using the real `Canvas` contract:

1. Create `common/kubuno-desktop-gfx` (Color, Rect, Affine, Path, TextFormat, TextAlign, Image).
2. Port `kubuno-drive-desktop-app-controls` (6.2k lines: `Canvas`, `Theme`, `TextFormats`, vector icons, and the
   Files widgets: button, switch, breadcrumb bar, toolbar, sidebar, scrollbar, storage bar/ring, omnibar) to those
   types on a branch; `renderer.rs` and the D2D geometry building move under `cfg(windows)`; vector icons parse to
   `kurbo::BezPath`. The crate must `cargo build` on Windows, Linux and macOS.
3. A portable `Canvas` implementation on tiny-skia + parley/fontique/harfrust/skrifa with one bundled UI family.
4. A `canvas-parity` example: a fixed widget sheet (each widget, each state, light/dark) rendered to PNG at
   1.0/1.5/2.0 by (a) the portable canvas on Windows, Linux (.100) and macOS (.23), (b) the existing Direct2D
   `Painter` on Windows (detached renderer, read back). A tiny live viewer window may use winit (fast to write) to
   show the sheet with hover.
5. Report: byte comparison across OS, SSIM and bounding-box comparison against D2D, frame times, binary size delta,
   and a montage for the owner.

Go criteria: bit-identical sheets between Windows-x86_64 and Linux-x86_64, within tolerance on macOS-aarch64;
widget boxes identical to D2D; acceptable look in the owner's review; frame time within budget.

**S2 - Platform layer spike (~2 person-weeks, can run in parallel with M1).** One window with Kubuno-drawn title bar
(move, resize, maximise), a button opening a **modal dialog through a nested `run_until`** that returns a result
synchronously, a menu popup that **overflows the window** (xdg_popup on Wayland), text typed with an IME, on GNOME
Wayland and GNOME Xorg (.100) and macOS (.23). Go criteria: all behaviours work with the own backends; decide
definitively between own backends and winit (+ coroutines) with measured effort.

**S2 results (2026-10-16, branch `wip/portable-s2`, crate `common/kubuno-desktop-platform`).** The `Backend`
trait (window/popup create and destroy, present a premultiplied RGBA frame, move/resize/maximise/minimise/window
menu requests, enable for modality, cursors, IME area, chrome regions, a blocking `wait(deadline)`, a thread-safe
wake handle, a live-pump hook for OS-owned modal loops) sits under one portable `Platform` written once: window
registry, per-window handlers, the re-entrant `run_until`, modality (input to blocked windows dropped, their last
frame kept), popup dismissal, client-side title-bar hit-testing, click counting, timers, wakers, redraw coalescing,
host-level event injection. The `s2-demo` example (title bar, nested modal dialogs to depth 3, a menu that overflows
the window, an IME text box, all drawn by the raster canvas in Selawik) ran visibly with captures on Windows,
GNOME Xorg (.100), GNOME Wayland (nested `gnome-shell --nested --wayland --no-x11` on .100) and macOS (.23).

| Behaviour | Win32 | X11 | Wayland | AppKit | winit (Win / X11 / Wayland / macOS) |
|---|---|---|---|---|---|
| Drawn title bar: move, resize (live repaint), double-click maximise, window menu, close | yes (real input) | yes (real input) | yes (real input) | maximise/min/close yes; drag not tested (no Accessibility permission) | yes / yes / yes but window menu untested / **maximise does nothing**, no `drag_resize_window` |
| Nested modal dialog, synchronous result | yes, owner OS-disabled | yes (transient + modal state) | yes (`set_parent`) | yes | yes on all four (`pump_app_events` is re-entrant from outside the pump), owner never OS-disabled |
| Menu overflowing the window | yes, non-activating, shadow | yes, override-redirect | yes, `xdg_popup` + positioner + grab | yes, non-activating `NSPanel` | **unusable on Windows** (popup takes activation, clicking an item dismisses it) / yes / **unusable on Wayland** (a toplevel that takes focus, closes after 4 ms) / placed under the Dock |
| IME | IMM32 path only synthetic (no Japanese IME installed on .101) | Mozc pre-edit + commit, **pre-edit garbled by the `xim` crate** | Mozc via text-input-v3, correct | Kotoeri, correct (in-process key feed) | X11 OK; Wayland pre-edit loops; others untested |
| Dead keys | yes (AZERTY `^`+`e`) | yes without IBus; lost through `xim` | not testable (nested keymap) | yes | Windows and X11 yes |
| Cursors, DPI, timers, cross-thread wakes | yes (1.75) | yes (1.25 from Xft.dpi) | yes (1.0 nested) | yes (2.0) | yes |

Measured size of the spike: portable layer 975 lines (`lib.rs`) + 115 (`keys.rs`); backends Win32 815, X11 1077,
Wayland 967, AppKit 823 (+346 for the in-process IME test), winit 447. Agent wall-clock: about 1 h per own backend.

**Decision: own backends.** The study's premise that winit cannot run nested modal loops is wrong (pumping from
outside works on all four systems), but winit fails where it cannot be worked around from outside: popups (no
non-activating popup on Windows, no `xdg_popup` on Wayland, no work area on macOS), window-system modality and
owned windows outside Windows, maximise of an undecorated window on macOS, edge resizing on macOS. Those are the
menus, combo lists and tooltips of every Kubuno window (`host::popup`, 78 uses); fixing them means owning the
platform code anyway. winit stays only as a comparison backend behind the `winit` feature and is not shipped.
Open items for M4: replace the `xim` 0.4 decoder (Latin-1 commits, doubled pre-edit) or talk to IBus/Fcitx over
D-Bus; Wayland fractional scale, viewporter, cursor-shape and damage; real-input runs on macOS (grant Accessibility
to the test runner) and a Japanese IME on a Windows test machine; X11/Wayland/AppKit live-resize repaint through
the live pump; transparency for rounded corners and client-side shadows.

### 5.3 Milestones and acceptance tests

| Milestone | Content | Acceptance test |
|---|---|---|
| **M0** Decisions | D1-D8; font files selected and licence files added | written decisions recorded in the desktop README |
| **M1** De-Windows the paint types (Windows only) | `kubuno-desktop-gfx`; Canvas/ControlCanvas/Graphics/TextFormats/Theme/Visuals on portable types in every framework crate and the apps; private DWrite factories removed; Canvas v2 primitives added and implemented by the D2D backend; office painters moved onto Canvas v2 | Windows: gallery pages and Documents screenshots **bit-identical before/after** (D2D backend), all tests green; `cargo check -p kubuno-drive-desktop-app-controls` on Linux and macOS |
| **M2** Portable renderer + text + fonts | `kubuno-render-core` (raster, glyph cache, tile damage, shadows, images), `TextEngine` on parley, bundled fonts, frozen Win11 visuals table and themed-part recipes, `graphics/raster.rs` executor | Offscreen render of **all gallery pages** and all framework `.kbview` samples identical on Windows, Linux, macOS (1.2 tolerance); D2D comparison report reviewed by the owner |
| **M3** Framework crates to `common/` | move app-controls, controls (minus host backend), ui, views, print model, resources, `kubuno-desktop`, data, shell-controls, header-data, views-ls, storage components; host split into `kubuno-desktop-host` + `kubuno-desktop-platform` trait with the Win32 backend; CI matrix builds `common/` on 3 OS | `cargo build` + `cargo test` of the framework and the gallery (headless mode) on Linux and macOS in CI; Windows behaviour unchanged (gallery, shell, Documents smoke tests) |
| **M4** Platform hosts | Wayland, X11 and AppKit backends: windows, nested modal loops, popups, CSD, input, DPI, cursors, timers, wakers, presenters, accessibility adapters | Gallery **interactive** on .100 (GNOME Xorg and GNOME Wayland sessions; plus a KDE and an XFCE check) and .23: every page captured through `KUBUNO_CAPTURE_FRAME` and compared with the Windows capture of the same page and scale (identical); scripted interaction replay identical; Orca/VoiceOver read the gallery buttons |
| **M5** Platform services | clipboard (multi-format), IME area, DnD, file dialogs, notifications, tray, theme/accent, settings component, dates, printing (PDF backend + IPP) | per-service checklist on .100 and .23: copy/paste rich content between two Kubuno apps and plain text with gedit/TextEdit; Japanese input (IBus / macOS) in a text box and a document; drop a file from Nautilus/Finder; open/save dialogs; print a gallery page to a CUPS queue and to PDF; dark mode follows the system |
| **M6** Kubuno Documents on Linux and macOS | `doc/fonts.rs` Measure on the text engine; painter -> Canvas v2; clipboard/IME/images onto the services and the `image` crate; dates portable; crate moved to `office/desktop/common`; linux/macos entry points run `DocumentWindow` | on .100 and .23: open the reference documents, **layout dump identical to Windows** (pages, line breaks, glyph x positions), page and ribbon captures identical at 1.0 and 2.0 to the Windows run on the portable backend; scripted edit session (typing, bold, image insert, undo, save to server) gives identical document JSON |
| **M7** Windows on the portable renderer, then the other apps | switch Windows' default backend (D2D kept behind a setting for one release); port spreadsheets, presentations, diagrams, whiteboard, data, projects, maths, script; calendar, chat, maps; the shell's Linux/macOS faces; drive explorer last | per app: its `.kbview` golden renders identical on 3 OS; Windows users' review of the text rendering change before release |
| M8 Packaging (outside this study) | Linux packages for the desktop apps, macOS signed/notarized `.app` | install and launch tests on clean VMs |

**M1 status (2026-10-16, branch `wip/portable-s1`).** Done for the core framework: every crate of
`core/desktop` paints with `kubuno-desktop-gfx` types; the Direct2D backend (host `Painter`, `D2dCanvas`, the
`Graphics` executor, shared helpers in `app-controls/src/d2d_v2.rs`) converts at its boundary; the ribbon, dock and
rich text formats are `TextFormat` values; Canvas v2 is implemented by Direct2D and tested offscreen. Vector icons
keep their SVG source so Direct2D still builds them with its own arcs (kurbo's cubic arcs would move pixels).
Acceptance met: gallery (20 pages, light and dark) and Kubuno Documents (backstage, ribbon, rulers, pages; light,
dark, 50 %) bit-identical before/after on Windows; framework tests and `clippy -D warnings` green;
`kubuno-drive-desktop-app-controls`, `-gfx`, `-fonts`, `-raster` check and test on Linux and macOS. The crates above
them still stop at their unconditional `windows` dependency off Windows (M3/M4). Not done in M1 (module
repositories untouched): the apps' own painters onto Canvas v2 and the removal of the `compat` aliases and of the
`graphics_renderer()`/`renderer()` escape hatches; calendar, chat and maps build unchanged, office needs an import
swap in 6 files plus its Documents painter's `Canvas` impl, drive's own painter needs the same port.

**M2 status (2026-10-16, branch `wip/portable-s1`).** The CPU renderer `kubuno-desktop-raster` (tiny-skia 0.12,
parley 0.12, skrifa 0.44, kurbo) implements the whole `Canvas` (v1 and v2) and paints any framework screen
instead of Direct2D:

- *Geometry*: rects, rounded rects (D2D radius clamping), inward focus outline (`paint_field_outline`:
  `inflate(2)`, radius + 2, width 3), lines and pens (dash arrays in stroke-width units, odd arrays doubled, dash cap
  = end cap), paths with exact SVG arcs (`kurbo::SvgArc`), linear and radial gradients (ellipse squeeze, pad).
- *Clips*: rect, rounded and path clips as a stack of device boxes; a coverage mask is built lazily, bounded to the
  clip box, and only when a primitive crosses an edge; pixel-aligned rect clips never build one.
- *Layers and transforms*: `push_transform` composes (offsets observed by the host for scrolling); `push_layer`
  with opacity 1 is a clip, otherwise a pooled pixmap that is cleared and composited only over its drawn box.
- *Text*: `TextFormat`/`TextLayout` (ranged runs: family, size, weight, style, colour, underline, strikethrough,
  gradient brush), alignment, wrapping, trimming with an ellipsis, DirectWrite line boxes (line gap above the first
  line, `USE_TYPO_METRICS`), UI families mapped to the bundled Selawik, document families (Arial, Georgia, Times,
  Consolas...) taken from the OS font directories through `SystemFontIndex`, per-OS symbol fallback for characters
  Selawik lacks (`KUBUNO_FONT_FALLBACK=none` disables it), glyph masks cached per subpixel phase and, for rotated or
  sheared text, per quantised matrix.
- *Images and icons*: vector icons from their SVG source, Fluent glyph icons, bitmap images (pattern shader,
  source rect in image DIP like D2D, nearest sampling at 1:1), image cache released with the context, shadows.
- *Hosts*: `KUBUNO_RENDERER=raster` paints a live window (Windows) through the raster backend and presents the
  pixmap; `KUBUNO_OFFSCREEN=<png>` (+ `_SIZE`, `_SCALE`, `_BACKEND=raster|d2d|d2d-gpu`, `_FRAMES`) renders the
  main window of any app offscreen, with a frozen clock, and writes the PNG plus a frame-time file;
  `kubuno-desktop-gallery --render-to-png DIR` / `--compare DIR` do the same for every gallery page and produce
  SSIM, edge-agreement and heat-map reports. `KUBUNO_UI_FONT=bundled` makes Direct2D use Selawik too, for parity.
- *Portability*: `kubuno-desktop-controls`, `-ui` and the gallery compile, pass clippy and render offscreen on
  Linux and macOS (`windows` crates under `cfg(windows)`, the Win32 host in `host/win32.rs`, a frozen Windows 11
  visuals table off Windows, UxTheme ids through a portable shim). WinForms-replica themed parts are still drawn
  from UxTheme pixels on Windows only; elsewhere their classic recipe is used (gallery pages do not use them).

Acceptance (Selawik in both backends, D2D on WARP, 1280 x 800 DIP; reports and diff images in
`C:\kubuno-build\ui\m2\{gallery,gallery2,documents}`): every gallery page (20 pages x light/dark x 1.0/2.0) and
Kubuno Documents (rich fixture and three-page envelope, light/dark, 1.0/2.0) is at or above SSIM 0.99. Lowest:
gallery 0.9933 at 1.0 (`fields-dark`), 0.9913 at 2.0 (`dialogs-dark`); Documents 0.9939 (`rich-light-1.0`).
Geometry: 98.4-100 % of edge pixels of either render lie within 1 px of an edge of the other, 99.8-100 % within
2 px; the rest is text wrapped at a different break (DirectWrite and parley line-break rules differ for emergency
breaks in long tokens) and antialiasing of glyph stems (no hinting, no ClearType in the raster).

Cross-OS (raster, the 80 gallery renders): Windows x86_64, Linux x86_64 (Ubuntu GNOME) and macOS aarch64 produce
**byte-identical PNGs for 72/80 with `KUBUNO_FONT_FALLBACK=none`**; the 8 others (`editors` and `richtext`) show the
OS's installed font list or a document monospace font, which differ by OS (decision D2: bundle those fonts). With
the default symbol fallback the OS fonts differ (Segoe UI Symbol / Apple Symbols / DejaVu), so pages with arrows
and symbols differ (12/40 identical at 1.0). Documents does not build off Windows yet (office crates, M6).

Frame times at 2560 x 1600 (scale 2, median, steady frames, full repaint, single thread):

| Screen | Raster Windows | Raster Linux (.100) | Raster macOS (.23, M-series) | D2D WARP | D2D GPU |
|---|---:|---:|---:|---:|---:|
| gallery `buttons` | 7.2 ms | 7.5 ms | 5.7 ms | 6.9 ms | 6.5 ms |
| gallery `composition` | 11.6 ms | 13.3 ms | 8.0 ms | 4.9 ms | 4.4 ms |
| gallery `lists` | 13.0 ms | 15.2 ms | 12.5 ms | 5.6 ms | 4.9 ms |
| Documents rich fixture | 27.3 ms | - | - | 11.2 ms | 8.3 ms |
| Documents three pages | 17.8 ms | - | - | 5.5 ms | 4.6 ms |

Notes for M7 (tiles and damage), as written at the end of M2: a full repaint cost 2-3x Direct2D, so the switch
needed damage tracking. These notes were acted on by the performance work below.

**Performance (the renderer part of M7, pulled forward; 2026-10-16, branch `wip/portable-s1`).** The CPU renderer
is now a display-list renderer with tile damage and all-core rasterisation; see 5.3.1.

Remaining for M3/M4: frozen recipes for the UxTheme themed parts; image decoders off Windows (only PNG is decoded there; SVG,
JPEG and ICO still go through WIC/Direct2D); fonts to bundle for fallback and monospace (D7) so all pages are identical; DirectWrite line-break parity
for emergency breaks; the window/presenter layer of each platform (the raster presenter exists only on Win32);
office Documents' painter port onto `&dyn Canvas` (prepared in a scratch copy, not committed in the module
repository) and its crate moves.

**Windows switched to the portable renderer by default (step 0, 2026-10-16, `wip/portable-s1`).** See the end of
5.3.1: `KUBUNO_RENDERER=d2d` or `host::prefer_direct2d(true)` keeps Direct2D for one release; popups are layered
windows; SSIM >= 0.99 against Direct2D on every gallery and Documents render.

**M3 status (2026-10-19, `wip/portable-s1`).** Done. The whole framework moved from `desktop/windows/` to
`desktop/common/` and compiles on Windows, Linux and macOS: the facade `kubuno-desktop`, `-ui`, `-controls`,
`-views`, `-print`, `-resources`, `-data`, `-data-tool`, `-header-data`, `-shell-controls`, `-views-ls`,
`-app-storage-components`, the gallery and `kubuno-drive-desktop-app-controls`. Only `kubuno-desktop-shell` (the
shell's Windows face) stays in `desktop/windows/`; the `linux/` and `macos/` entry points run the shell's common app.
The `windows`/`windows-sys`/`windows-core`/`windows-numerics` crates are gated under `cfg(windows)` (they compile
empty off Windows); the Direct2D/Win32/OLE/UIA/XPS code is `cfg(windows)` with honest non-Windows paths: the system
file dialogs, the notification icon and printing report they arrive with the platform services (M5); the document
date (chrono), the UI culture (POSIX locale vars, `NSLocale` on macOS) and the splash content/design are portable;
the splash window and the SVG/preview/themed-part rasterisers stay Windows-only for now. `Kubuno.Core.slnx` points at
the moved crates, with new projects for gfx, fonts, raster and platform. Verified: `cargo clippy --workspace
--all-targets -D warnings` clean on Windows; the gallery and the printing stack clippy-clean on
`x86_64-unknown-linux-gnu` and `aarch64-apple-darwin`; the gallery renders offscreen on .100. A cross-C-compiler is
needed to build the facade's `ring`/`rustls` dependency off Windows from a Windows host, so the facade's full
Linux/macOS build is confirmed on .100/.23 and in CI, not from the Windows box.

**M4 host status (2026-10-19, `wip/portable-s1`).** The framework host is rebuilt on `kubuno-desktop-platform`
(`host::portable`, 1.1k lines): one `PHost` per window with the same `Frame`, input queue and latches, the Kubuno
title band and client-side decorations, floating surfaces as platform popups (`Placement::At`, `grab`), nested modal
`run_until`, timers, wakers, cursor, IME area, `KUBUNO_CAPTURE_FRAME` and `KUBUNO_RASTER_STATS`. `host::run` /
`run_scoped` / `open_window` / `screen_geometry` dispatch between the Win32 host (default on Windows) and the portable
host; `KUBUNO_HOST=platform` selects the portable host on Windows. The frame is recorded
(`RasterCanvas::recording`), then rasterised into the buffer the backend lends (`Backend::draw`, one buffer per
window, dirty rectangles only). Verified on Windows: the gallery runs under `KUBUNO_HOST=platform` with its title
bar, identical rendering, input and a combo popup overflowing the card, ~0.5 ms steady frames.

**M4 backends.** The platform layer gained `Backend::draw` (lend the window buffer), `Placement::At`,
`PopupSpec::grab`, `set_visible`/`activate`/`set_size`/`set_min_size`/`set_fullscreen`/`screen_geometry`,
`WindowSpec::visible`, the `NotAllowed`/`Crosshair` cursors and two capabilities: `native_caption_buttons` (macOS
traffic lights, D3's exception) and `transparent_windows` (per-pixel alpha shown through; `false` on X11 without a
compositing manager, where the page draws square, opaque windows). The wheel sign is the web convention on every
backend (`dy > 0` = down).

*X11 - done, verified live.* MIT-SHM presenter (one segment per window = the buffer `Backend::draw` lends,
`XShmPutImage` per dirty rect, `ShmCompletion` wait with a 100 ms round-trip fallback, `PutImage` strip fallback),
a 32-bit ARGB visual when a compositor is present (opaque otherwise), a self-contained IBus D-Bus IME client
replacing the `xim` crate, layout-aware VK mapping, XInput2 smooth wheel, XSETTINGS scale/double-click, and the full
window-op set. Three blocking start-up bugs were found and fixed on the first live run: x11rb's `connect()` blocked
forever on this box's dead abstract socket (added a bounded abstract-then-filesystem connect, shared with the IBus
client); every `Shm` field being `Copy` meant `Shm { seg, ..shm }` left a temporary whose `Drop` ran `munmap`, so the
window painted into freed memory (rebuilt with a map guard); and the first frame was not mapped before the put.
Measured on .100 at scale 1.25: 30.7 us per dirty rect, idle RSS 53.7 MB, 0 round-trip fallbacks.

*Wayland - done, verified live.* `wl_shm` argb8888 presenter (one buffer per window, reused on release, a second
only while the first is held, then a full redraw), `damage_buffer` per rect, frame-callback pacing,
fractional-scale-v1 + viewporter, cursor-shape-v1, xdg-activation/xdg-dialog, text-input-v3, and the window-op set.
Measured: all five protocols bound, 0% of frames needed a second buffer, RSS 78.7 MB.

*AppKit - done, verified live on a Mac.* IOSurface present (one surface per window, `setContentsChanged` in place),
the native traffic lights and a native menu bar per D3's exception, and the full window-op set. Verified on a
MacBook Air (macOS 27.0.1, arm64 M1) on 2026-10-19, running in the user's Aqua session over SSH.

*Live verification (.100, GNOME 46).* The box is a **Wayland** session now (not Xorg as the plan assumed); X11 apps
run under **Xwayland :1**. The documented `XAUTHORITY=/run/user/1000/gdm/Xauthority` is stale (live cookie
`/run/user/1000/.mutter-Xwaylandauth.*`), and `xwininfo`/`xdotool`/`import` all **hang** because this box's abstract
X socket `@/tmp/.X11-unix/X1` is a dead, non-accepting listener (the same thing that first hung window creation). So
X11 and Wayland were each verified by the app's own presented-frame PNGs (`KUBUNO_CAPTURE_FRAME`, 9 captures each:
title bar, nested modal depth 3, menu popup overflowing by 201 DIP, maximise, tooltip), not by `xwininfo`. The
`transparent_windows` fallback is verified both ways: X11 reports `false` here (no compositor under Xwayland) and
draws opaque square popups, Wayland reports `true` and draws real transparent rounded corners. **Not verified live:**
real OS key/wheel/drag injection on X11 (no `ydotool`/`wtype`, `/dev/uinput` is root-only, `xdotool` hangs) - those
paths are unit-tested and reviewed only; Wayland fractional scale values 1.25/1.5 (the output is at 100%); and the
whole macOS path - now verified, see below. Linux captures in `C:\kubuno-build\ui\m34\linux-backend\`.

*Live verification (macOS, 2026-10-19).* On a MacBook Air (macOS 27.0.1, arm64 M1) in the user's Aqua session over
SSH (plain `ssh` reaches WindowServer here; `launchctl asuser` is not needed and fails as the same uid). The
cross-platform `s2-demo` produced the **same nine captures as Linux** (main window with the title bar, menu popup,
tooltip, maximise, two modal dialogs, pre-edit, tooltip) - identical layout, fonts (Selawik) and controls to the
Windows/Linux renders, at scale 2 (Retina, 1640x1200 px for the 820x600 DIP window); only the menu-overflow figure
differs (screen-relative window position). **Native chrome** (new `appkit-native-chrome` example): the window shows
the **real `NSWindow` traffic lights** at the top-left (close x=9, minimise x=32, zoom x=55 pt, 14x14, native style
and spacing) with Kubuno drawing the rest of the title bar around them and **no caption buttons of its own**; the
application has a **native `NSMenu` bar** with the app menu, `Fichier`, `Édition`, a View menu titled **`Affichage`**
(carrying "Activer le mode plein écran", Cmd+Ctrl+F), `Fenêtre` and `Aide` (the system augments `Édition` with
Dictation/Emoji and `Fenêtre` with the window list, confirming they are real native menus). The traffic-light proof
uses an in-process view readback (`cacheDisplayInRect:`), so it needs no Screen Recording permission. `appkit_m4_test
--no-inject` **PASSES** every pure platform operation: `set_visible`, `screen_geometry`, `set_size`, `set_min_size`,
`set_maximized`/restore, popups (`Placement::At`, transparency, click-through tooltip, press-outside dismissal),
wheel sign/scale, IME `firstRectForCharacterRange`, `set_fullscreen` on/off, `minimize`, `activate` (window key and
app active), and `set_visible(false)`. **Presenter perf** (Retina 2560x1600, release): a few dirty rects draw in a
**0.48 ms** median (paint 0.33, present 0.13, Core Animation flush ~0.00); a full-window frame in **2.2-2.9 ms**
median; an idle frame in 0.025 ms. RSS ~21 MB. **Not verifiable live over SSH** (an app launched this way is not the
frontmost/key app, so AppKit does not run its text-input or nested tracking loops for it): the text commit of plain
keys and the full Japanese Kotoeri conversion (decision D4's modifier remapping itself PASSES - Command reported as
`ctrl`, Control as `meta` - and `appkit-ime-test` does commit a dead key, "ê"); posted-event live resize and caption
clicks. Screen Recording is not granted (`CGPreflightScreenCaptureAccess` false), so the window-server pixel checks
of `appkit_m4_test` degrade to INFO - the visual proof comes from the app-internal readbacks instead. Captures in
`C:\kubuno-build\ui\m34\macos\`.

*Raster fix found during Linux bring-up.* `render_region` now clamps the dirty rectangle to the pixels the view
actually backs (`View::bounds()`). A rect larger than the window (DIP-to-pixel rounding) previously indexed past the
buffer: harmless slack on a heap `Vec`, but a fault past the last page on the page-exact SHM / `wl_shm` mappings the
new backends present from.

#### 5.3.1 Renderer performance (M7, pulled forward, 2026-10-16)

**Profile first (M2 code, release, 2560 x 1600, sampled with a stack-walking profiler).** Gallery pages: about a
third of the time went into clip masks (every masked clip allocated, filled, combined and freed a 4 MB
surface-sized mask), a fifth into large opaque fills streamed through 16 MB of memory several times per frame, a
tenth into tiny-skia's supersampled scan conversion, the rest into glyph and shadow blending; the widgets' own code
was about 1 %. Documents: the same masks, bicubic image sampling (~8 %), masked path fills. Build settings changed
nothing measurable on that code (fat LTO with one codegen unit, `x86-64-v2`, `x86-64-v3`: within the noise of this
4-vCPU machine): the costs were memory traffic and algorithms, not instruction selection. On the final code
`x86-64-v3` is still within the noise (with the same bytes) and fat LTO with one codegen unit is 6 % slower (17 of 20
gallery pages): both rejected; the kernels are written so the baseline SSE2/NEON vectorises them, and no runtime
CPU detection is needed.

**What the renderer does now** (`common/kubuno-desktop-raster`):

1. **Record, then rasterise.** The canvas (`canvas.rs`) runs the paint code and resolves every call into
   device-space ops (`display.rs`): text shaped and its glyph masks looked up, shapes flattened into fixed-point
   geometry (cached), images turned into paints, clips into clip nodes. Each op carries its INK bounds (every pixel
   it can write, anti-aliasing, glyph overhang, shadow blur and the 2 DIP focus outline included, cut by its clips)
   and a content hash. Recording a gallery page costs 0.2-0.5 ms.
2. **An exact-area scan converter for any rectangle** (`scan.rs`): the cell algorithm of FreeType/AGG in integer
   arithmetic, with every edge/row and edge/column crossing computed in closed form from the edge's global end
   points. Rasterising a sub-rectangle only selects rows and columns (the covers of cells left of it are folded with
   the same closed forms): **a tile gets exactly the bytes of a whole-surface pass**. Solid interiors come out as
   spans (fills), so a large rounded rect costs its two edges per row plus a memset. It replaces tiny-skia's path
   filling for rects, rounded rects, strokes (tiny-skia's stroker builds the outline), icons, paths, clip masks and
   layer clips; tiny-skia still rasterises glyph masks (cached) and parses/strokes paths.
3. **Translation-exact coordinates.** Device position = linear map of the local point + fractional translation,
   rounded to 1/256 px, + the whole-pixel offset added last in integers. Content moved by whole device pixels is the
   same geometry with another offset: the same pixels moved (the precondition of a scroll blit, below).
4. **Integer blending on 16-bit lanes** (`blend.rs`): source-over and its variants written four pixels at a time so
   the compiler vectorises them with plain SSE2/NEON multiplies (identical results on every CPU, no target feature
   needed). Clip masks are tile-sized and summarised per row (zero outside `[nz0, nz1)`, full inside
   `[full0, full1)`): drawing through a rounded clip only pays per-pixel masking on its anti-aliased rim.
5. **Images as a paint** (`sample.rs`): tiny-skia's filters (nearest, bilinear, its bicubic) evaluated per device
   pixel from global coordinates; axis-aligned draws are separable (column taps kept for the span, a vertical pass per
   source column). No scaled copy is kept. Gradients: a 256-entry LUT per brush (`gradient.rs`).
6. **Tiles and damage** (`tiles.rs`): 128 px tiles; each tile's hash folds the hashes of the ops that touch it, in
   order. A frame rasterises only the tiles whose hash changed; between frames only the hashes are kept (one `u64`
   per tile: 260 for 2560 x 1600). Opacity layers are cut to the bounds of what was drawn in them.
7. **All cores.** Dirty tiles are rasterised in horizontal strips (contiguous rows: disjoint slices of the one frame
   buffer, no unsafe sharing), handed out one at a time from a shared queue to every logical CPU, the calling (UI)
   thread included (`in_place_scope` on one process-wide rayon pool whose idle threads sleep). Strips get thinner
   with more threads (at least two per thread). Below four tiles' worth of dirty pixels the frame stays on the
   calling thread. `KUBUNO_RENDER_THREADS=n` overrides the count.
8. **Bounded caches** (`lru.rs`): byte caps with least-recently-used eviction - glyph masks 2 MB (+0.5 MB for rotated
   text), shaped text 2 MB, flattened shapes 1 MB, shadows 1 MB, image icons 1 MB - released when the window is
   minimised, hidden or idle for 10 s. Shadows are stored as their edge bands only (rows and columns away from the
   corners repeat one value, bit for bit): a dialog's shadow takes kilobytes instead of megabytes.
9. **Present on Windows** (`controls/src/host/raster_present.rs`): the usual window is rasterised straight into its
   DIB section in BGRA (the channel order is a property of the target; source-over treats red and blue alike, so the
   BGRA frame is the RGBA frame with its bytes swapped, exactly) and the dirty rectangles are `BitBlt`ed: no swap
   chain, no second copy. Floating panels and host-rounded windows (per-pixel alpha) keep their composition swap
   chain and upload only the dirty rectangles into a kept bitmap. `KUBUNO_RASTER_OVERLAY=1` shows the frame times,
   `KUBUNO_RASTER_STATS=<file>` logs them per frame.

**Determinism.** Unit tests render a scene using every op kind (rotated and gradient text, layers with clip paths,
nested rounded clips, scaled and 1:1 images, shadows, erasing, scroll offsets, transforms) with tiles of 16, 37, 64,
128, 256 and 300 px and 1, 2, 3, 4, 8, 16 and the machine's number of threads, and incrementally (only the damaged
tiles of a sequence of frames): every result is byte-identical to the single-threaded whole-surface render; the BGRA
render is the RGBA render swapped. The 80 gallery renders (light/dark, scale 1 and 2) are byte-identical between
the single-threaded whole-surface render and tiles + damage on 1, 2, 3, 4 and 8 threads, and odd tiles (61 px), on
Windows, Linux and macOS; the 8 Kubuno Documents renders likewise on 1, 2, 4 and 8 threads with damage. Across
systems (`KUBUNO_FONT_FALLBACK=none`) Linux and macOS give the same 80 PNGs, Windows the same 72 of them: the 8
others are again `editors` and `richtext`, which show OS fonts (as in M2, decision D2).

##### Results

Release builds, 2560 x 1600 (scale 2), medians of steady frames. Windows: the M2 machine, a 4-vCPU VM on a Ryzen 9
5900X, interleaved A/B runs (3 rounds, noise about 10 %). Linux: .100, 8 logical CPUs, x86_64. macOS: .23, MacBook Air,
8 cores, aarch64 (shared with another build job during the runs: an upper bound). "Now" is commit `e10d18f5` + the
present fix below. D2D WARP is Direct2D on the WARP software device, which also uses several cores.

*Full repaint, Windows, gallery pages and Kubuno Documents (ms):*

| Screen | M2, 1 thread | Now, 1 thread | Now, 4 threads (default) | D2D WARP | D2D GPU |
|---|---:|---:|---:|---:|---:|
| buttons | 8.31 | 3.92 | 1.49 | 6.77 | |
| color | 22.45 | 9.27 | 2.61 | 8.23 | |
| composition | 12.65 | 5.12 | 1.60 | 4.83 | |
| containers | 15.61 | 5.26 | 1.65 | 6.03 | |
| datetime | 8.61 | 4.99 | 1.34 | 4.34 | |
| dialogs | 15.98 | 5.67 | 1.67 | 7.37 | |
| display | 9.86 | 3.99 | 1.26 | 6.12 | |
| docking | 32.29 | 6.44 | 2.12 | 7.33 | |
| editors | 13.18 | 5.01 | 1.63 | 7.87 | |
| feedback | 11.99 | 5.11 | 1.82 | 8.88 | |
| fields | 9.91 | 4.05 | 1.48 | 9.20 | |
| lists | 13.73 | 4.66 | 1.71 | 5.17 | |
| navigation | 10.23 | 3.73 | 1.23 | 4.80 | |
| range | 9.09 | 4.05 | 1.35 | 4.51 | |
| ribbon | 18.81 | 5.50 | 1.78 | 6.62 | |
| richtext | 15.69 | 5.60 | 1.72 | 6.69 | |
| tables | 18.55 | 6.30 | 2.03 | 5.22 | |
| text | 8.30 | 3.65 | 1.29 | 7.32 | |
| titlebars | 8.49 | 2.89 | 0.89 | 2.23 | |
| views | 10.42 | 4.25 | 1.38 | 3.24 | |
| **20 pages** | **274.2** | **99.5** | **32.1** | **122.8** | |
| Documents rich fixture | 23.4 | 13.8 | 7.9 (7.1 on 3) | 8.8 | 8.4 |
| Documents three pages | 15.4 | 5.5 | 3.0 | 4.4 | 4.6 |

Every gallery page is faster than Direct2D WARP with the default thread count (2.6 ms at most); on one thread, six
pages (color, composition, datetime, tables, titlebars, views) are 0.3-1.1 ms slower than WARP. A Documents frame
includes Documents' own paint code (about 4.5 ms for the rich fixture, single-threaded): the rich page is 7.9 ms, under
the 11 ms target, with two threads or more, not on one (13.8 ms).

*Scaling (sum of the 20 gallery pages, ms, and speed-up over one thread):*

| Threads | Windows (4 vCPU) | Linux (8 CPUs) | macOS (8 cores) |
|---:|---:|---:|---:|
| M2, 1 | 274.2 | 286.3 | (buttons 5.7, composition 8.0, lists 12.5 ms) |
| 1 | 99.5 (1.00) | 116.7 (1.00) | 82.0 (1.00) |
| 2 | 52.0 (1.91) | 60.4 (1.93) | 43.8 (1.87) |
| 3 | 39.5 (2.52) | | |
| 4 | 32.1 (3.10) | 36.6 (3.19) | 31.7 (2.59) |
| 8 | | 27.3 (4.28) | 25.1 (3.27) |
| slowest page at the maximum | color 2.61 ms | color 2.23 ms | color 2.20 ms |

Documents on Windows: rich fixture 13.8 / 8.8 / 7.1 / 7.9 ms on 1 / 2 / 3 / 4 threads, three pages 5.5 / 3.5 / 3.7 /
3.0 ms (the application's paint code is serial). Per page on Linux, M2 -> now (1 thread) -> now (8 threads): buttons
7.65 -> 3.88 -> 1.42, composition 11.14 -> 5.67 -> 1.10, lists 13.45 -> 5.91 -> 1.52, docking 31.49 -> 7.95 -> 1.61; on
macOS (now, 1 -> 8 threads) buttons 3.43 -> 1.05, composition 4.83 -> 1.40, lists 3.63 -> 1.28, docking 4.63 -> 1.45.

*What paid (Windows, one thread, sum of the 20 pages; one interleaved run on a busier machine, so the absolute
numbers are higher than above):* M2 329 ms -> display list, exact-area scan converter, integer blending, images as
paints 154 ms (-53 %) -> compact shadow maps and the reworked blend kernels 112 ms (-27 %; dialogs 13.4 -> 5.3,
titlebars 7.7 -> 2.8) -> mask row summaries and span-wise clipping 113 ms (overall within the noise, but docking
13.7 -> 7.0 and ribbon 7.4 -> 5.6: they pay on clip-heavy screens) -> presenter, threads and memory work 108 ms; then
all cores divide by 3.1 (4 vCPU) to 4.3 (8 CPUs). Damage makes most interactive frames rasterise 0-2 tiles of about
250.

*Interactive frames, Windows, live window 2216 x 1668, 4 threads, paint-to-present median / p90
(`KUBUNO_RASTER_STATS`):*

| Action | Frame | Of which: app paint + recording / rasterise / present | Tiles redrawn |
|---|---:|---|---:|
| gallery: caret blinking in a text field | 1.03 / 1.41 ms | 0.75 / 0.11 / 0.12 ms | 1 |
| gallery: typing a character | 1.11 / 1.16 ms | 0.85 / 0.10 / 0.13 ms | 2 |
| gallery: pointer moving (no visual change) | 0.87 / 0.95 ms | 0.81 / 0.01 / 0.00 ms | 0 |
| gallery: opening a combo menu (main window) | 0.72 / 1.89 ms | 0.68 / 0.01 / 0.00 ms | 0-14 |
| gallery: menu popup, hover inside it | 1.86 / 1.97 ms | 0.02 / 0.20 / - ms | 18 |
| gallery: menu popup, first frame | 23.5 ms | window creation + `DwmFlush` | 18 |
| Documents (34 pages): caret blinking | 5.30 / 5.63 ms | 5.09 / 0.08 / 0.11 ms | 1 |
| Documents: typing a character | 12.19 / 14.95 ms | 11.94 / 0.09 / 0.12 ms | 2 |
| Documents: a wheel-scroll frame | 7.53 ms | 4.47 / 1.26 / 1.42 ms | 134 of 234 |

The 2 ms target is met in the gallery except the first frame of a popup (the popup path, not the renderer), and missed
in Documents: the renderer's share of a caret or typing frame is 0.2 ms, the rest is Documents' paint code (in a
profile of typing, cloning and dropping its `LayoutSpan`s every frame and the heap traffic it causes take about half
of the busy time, the raster crate about 5 %).

*Scrolling.* A Documents wheel-scroll frame spends 1.26 ms rasterising the 134 moved tiles (4 threads; about 3-4 ms
on one) and 1.42 ms copying them to the window. An in-place scroll blit would save most of the 1.26 ms (about 3 ms on
one thread) and part of the present; the frame stays bound by the 4.5 ms of Documents' own paint code. Not
implemented (see the M7 notes).

*Memory.* Windows, live windows (client 2216 x 1668: the frame buffer is 14.8 MB), Private Bytes / Working Set in MB:

| Window | Renderer | Idle | After scrolling | After the idle trim |
|---|---|---:|---:|---:|
| Documents, 34-page file, 200 wheel notches | M2 raster | 103.2 / 150.5 | 100.5 / 149.5 | 100.5 / 149.5 |
| | now | 72.3 / 92.4 | 73.7 / 94.0 | 73.7 / 94.0 |
| | Direct2D | 49.1 / 97.1 | 50.3 / 99.1 | 50.3 / 99.1 |
| Gallery, 30 wheel notches | M2 raster | 55.1 / 93.7 | 51.6 / 90.5 | 51.6 / 90.5 |
| | now | 24.0 / 33.9 | 24.8 / 34.6 | 24.5 / 34.4 |
| | Direct2D | 11.6 / 49.7 | 11.8 / 50.6 | 11.8 / 50.6 |

Peak resident memory of an offscreen render of the 20 gallery pages at 2560 x 1600 (16 MB frame included):

| | M2 | now, 1 thread | now, all cores | now, all cores + damage |
|---|---:|---:|---:|---:|
| Linux (.100) | 120.3 MB | 103.7 MB | 104.5 MB | 104.5 MB |
| macOS (.23) | 296.2 MB | 273.2 MB | 273.8 MB | 273.9 MB |

Against M2 the renderer uses about 30 MB less private memory and 55-60 MB less working set on Windows, 16-23 MB less
peak RSS on Linux and macOS: the 8 MB budget for additions is not used, the masks and full-size layer pixmaps it
removed outweigh what it added. All cores cost 0.6-0.8 MB over one thread (tile-sized scratch and stacks). The caches
after a Documents session hold a few hundred KB (glyphs 81 KB, shaped text 53 KB, shapes 122 KB, shadows 1 KB) under
their caps. Direct2D's private bytes leave out its swap chain and driver memory. Off Windows there is no live window
yet (M4) and Documents does not build (M6), so idle/scrolled figures exist on Windows only.

*Regression checks.* SSIM against Direct2D WARP: the 80 gallery renders are all at or above 0.99 (lowest 0.9926 at
1.0, `text-dark`; 0.9907 at 2.0, `dialogs-dark`; M2: 0.9933 and 0.9913), the 8 Documents renders too (lowest 0.9944,
`rich-1.0`; M2: 0.9939). Raster and Direct2D are rendered in separate processes (rendered in one process, a global
dock group counter made `docking` differ between them).

*Research digest.* Adopted: integer kernels vectorised at the baseline instead of tiny-skia's compile-time SIMD
pipelines, and exact-area anti-aliasing instead of supersampling (together with the display list: -53 %, see above);
the tile model with INK bounds (hashes only between frames; interactive frames redraw 0-2 tiles); parallel bands
(contiguous strips, -68 % on 4 vCPU, -77 % on 8 CPUs), with global coordinates instead of a band-local translate so
the bytes do not depend on the bands; a byte-capped glyph cache (2 MB); no scaled image cache at all (images are
sampled per pixel, separably for axis-aligned draws: a bounded `SampleScratch` per thread), which also meets the
"never cache a once-drawn or > 1 MB scaled image" rule trivially; a 256-entry gradient LUT; rendering in the
presenter's byte order (the R/B swap is a property of the target: no conversion pass). Rejected: content-space scroll
caching (memory; the in-place scroll blit is the plan instead), `x86-64-v3` and LTO builds (no gain or slower, above),
DXGI flip model for now (+32-48 MB, see the M4 notes). Not spiked: `vello_cpu` - the in-house rasteriser already
beats Direct2D WARP and gives tiles that are byte-identical for any thread count and tile size, which damage relies
on; a replacement would have to pass the same determinism, cross-OS and SSIM gates and have its per-thread buffers
measured against the 8 MB budget. It stays an option if path-heavy apps (diagrams, whiteboard) turn out slow.

*Present fix found by the live tests.* Windows clips GDI output to the screen: a window opened partly off screen
(the default cascade does that) and then moved back showed white where it had been cut off, because the paint
Windows asks for then brings no damage. The presenter now copies the whole frame while any of it is cut off, and a
paint whose update region is smaller than the window (an exposure, since the host's own requests cover the whole
window) also copies everything; a window shown again or a display change does the same. Covered windows are not
affected (DWM does not clip them).

**Notes for M4 (presenters).** Render straight into the buffer the presenter hands over, in its byte order: the
renderer writes RGBA or BGRA rows with any stride (`Surface`), so no conversion pass is needed anywhere.

| OS | Buffer format | Present |
|---|---|---|
| Windows (done) | DIB section, BGRA (`BI_RGB` 32 bpp, top-down) | `BitBlt` of the dirty rectangles; composition swap chain kept for per-pixel-alpha windows (dirty rectangles uploaded into a kept bitmap). A DXGI flip-model swap chain with `Present1` dirty/scroll rectangles is a later option: it needs the CPU frame plus 2-3 back buffers (+32-48 MB at 2560 x 1600) and copying the union of the last frames' dirty rectangles. |
| Wayland | `wl_shm` `argb8888`/`xrgb8888` (mandatory; BGRA bytes in memory on little-endian) - `abgr8888` (RGBA bytes) is optional and needs no change either | `wl_surface.damage_buffer` per dirty rectangle; two buffers from one pool, re-copying the previous frame's damage into the buffer being reused (buffer age) |
| X11 | 32-bit visual, BGRA bytes (little-endian `ZPixmap`) | MIT-SHM `XShmPutImage` per dirty rectangle (plain `XPutImage` fallback); Present extension for pacing |
| macOS | `IOSurface` (or `CGBitmapContext`) with `kCGImageAlphaPremultipliedFirst` + `kCGBitmapByteOrder32Little` (BGRA bytes), or `PremultipliedLast` + `ByteOrder32Big` (RGBA bytes) | a `CALayer` whose contents is the IOSurface, locked and updated over the dirty rectangles in place (no new CGImage per frame) |

**Notes for M7 (what is left).** (1) *Scrolling*: see the measurements above (about 1 ms to gain per scroll frame on
4 threads, 3 ms on one); the coordinates are already translation-exact (whole-pixel moves give identical pixels), so
an in-place scroll blit (memmove the rows inside the scroll clip in the one frame buffer, `ScrollDC`/`BitBlt` within
the window, rasterise the exposed strip and what is drawn over the scrolled content) can be added without changing
widgets, by detecting a clip whose content hashes the same as last frame at another whole-pixel offset (per-op
hashes relative to the integer offset); scroll offsets must then be whole device pixels. No content-space tile cache
(memory). (2) *Application cost*: in Kubuno Documents most of an interactive frame is the application's own paint
and layout code, not the renderer (above): caching its layout instead of cloning it per frame is the next win there,
outside the renderer. (3) ~~Popups use a composition swap chain and wait for `DwmFlush`~~: done, see below.
(4) ~~The D2D backend stays the default~~: switched, see below.

**Windows switched to the portable renderer (2026-10-16, step 0 of the M3/M4 work, part of M7 pulled forward).**
`host::raster_present::raster_wanted()`: the portable renderer is the default; `KUBUNO_RENDERER=d2d` (environment,
wins) or `host::prefer_direct2d(true)` (application, before its first window) bring Direct2D back for one release.

- *No device for a usual window*: the GDI presenter needs none, so the host no longer builds an offscreen Direct2D
  renderer just for the text formats (they are `TextFormat` values kept by the host) and the system visuals
  (`Visuals::current`). Floating panels and host-rounded windows keep their composition swap chain (per-pixel
  alpha, the panel's blurred backdrop).
- *Popups*: layered windows (`WS_EX_LAYERED`) with their own DIB section and tile damage, handed over with
  `UpdateLayeredWindowIndirect` (dirty rectangle only when the popup neither moved nor changed size); the system keeps
  the pixels, so a popup shows its frame the moment it is shown - no swap chain, no `DwmFlush`. A hidden popup gives
  its frame back. Measured (gallery `composition`, combo list, 4 vCPU, `KUBUNO_RASTER_STATS`): first frame of the
  first popup of a window 7.3 ms including 2.5 ms of main-window present and the window creation (the popup's own
  part about 4 ms), a popup opened again 4.3 ms of which 2.3 ms is the main window (popup about 2 ms), hover inside
  the open list 0.6-2.4 ms with 10 of 18 tiles redrawn (before: 23.5 ms first frame, every tile on every hover).
- *What still needed Direct2D implicitly, and its answer*: SVG images from resources (`styled::load_svg_bytes`)
  render through `icon_image`'s software Direct2D target (no window device; the gate removed); the print preview's
  pages are plain pixels (`page_bitmap` keyed by device 0); `<SplashArtwork>` draws `splash::render_still` as an
  image when the canvas has no Direct2D renderer; the font picker enumerates through a DirectWrite factory only
  (`renderer::installed_font_families`). Unchanged and device-independent: WIC decoding (`Renderer::decode_image_file`,
  `styled::decode_bytes`, `icon_image`), UxTheme parts (`ThemeRenderer::draw_part_pixels`, CPU pixels). Printing keeps
  its own Direct2D device (`kubuno-desktop-print::engine::Surface`, XPS) until the PDF backend (M5).
- *Escape hatches*: `Canvas::graphics_renderer()` and `ControlCanvas::renderer()` return `None` under the portable
  renderer. In the framework, `Graphics` then runs its portable mode (Canvas v2), `color::raster` keys its cache by
  0. In the office apps, Kubuno Documents is fully on `Canvas` (scratch port), but **Presentations (slide canvas,
  slide panel, slide show), Diagrams (diagram canvas, shape gallery, stencil palette, templates dialog), Whiteboard
  (board canvas) and Spreadsheets (grid objects)** still draw raw Direct2D through `renderer()` and paint nothing
  there under the portable renderer: each needs `host::prefer_direct2d(true)` (one line in its `main`) when it moves
  to this framework version, until its painter is ported (M7).
- *Acceptance*: gallery and Kubuno Documents run visibly with the new default (`C:\kubuno-build\ui\m34\step0`);
  SSIM against Direct2D WARP: the 80 gallery renders >= 0.9914 (`dialogs-dark-2.0`), the 8 Documents renders >= 0.9944;
  memory (Private Bytes / Working Set, MB): gallery 16.5 / 27.8 (Direct2D 11.8 / 47.0; the raster presenter of the
  perf pass 24.0 / 33.9), Documents 34 pages after 200 notches 66.3 / 89.3 (Direct2D 49.8 / 93.7; perf pass 73.7 /
  94.0).

**Shared with the mobile renderer (`core/mobile/common/kubuno-mobile-render`).** Everything below the `Canvas`
implementation is independent of the desktop framework and could move to a `kubuno-render-core` crate used by both:

| File | API | Depends on |
|---|---|---|
| `geom.rs` | `Geometry`, `Builder` (move/line/quad/cubic/close in device units), `from_path`, `rect`, `Linear`, `Fx` hasher | tiny-skia `Path` (input only), libm |
| `scan.rs` | `Scanner::fill(geom, anchor, region, sink)`, `IRect`, `Sink`, `MaskSink` | nothing |
| `blend.rs` | `View`, `Coverage`, `MaskRow`, `clip_parts`, the source-over kernels | `kubuno-desktop-gfx::Color` (for `premul8`) |
| `gradient.rs`, `sample.rs` | `resolve(brush, affine)`, `Gradient::at`, `ImagePaint::row` | `kubuno-desktop-gfx` (`Brush`, `Image`) |
| `glyphs.rs` | `GlyphCache` (masks per font/glyph/size/phase, transformed glyphs) | skrifa, tiny-skia `Mask` |
| `lru.rs` | `Lru` (byte-capped, LRU, idle eviction) | std |
| `display.rs`, `render.rs`, `tiles.rs` | `DisplayList`/`Op`/`ClipNode`, `render_region`, `render`/`render_with`, `Damage`, `Surface`, `FrameStats` | the above, rayon |
| `shadow.rs` | compact layered `box-shadow` maps | `ShadowLayer`/`Rect` of `kubuno-drive-desktop-app-controls` (to move into `gfx`) |

Desktop-only: `canvas.rs` (the `Canvas` implementation: recording, Direct2D-compatible snapping and text box rules),
`text.rs` (parley over the bundled Selawik and the OS document fonts), `images.rs` (icon hooks). The mobile renderer
would record its `HostCanvas` calls into the same ops (its view tree is already retained, so damage per element is
natural) and present the strips it gets back.

### 5.4 Effort (person-weeks, indicative)

| Item | Size | Person-weeks |
|---|---|---:|
| S1 Canvas parity spike | M | 2-3 |
| S2 Platform layer spike | M | 2 |
| M1 Type migration + Canvas v2 + office painters | L (mechanical, wide: ~150 framework files, ~40 app files) | 4-6 |
| M2 Renderer, text engine, fonts, visuals freeze, themed-part recipes | L | 6-9 |
| M3 Crate moves, host/platform split, CI matrix | M | 3-4 |
| M4 Wayland + X11 backends | XL | 8-12 |
| M4 AppKit backend | L | 5-8 |
| M5 Services (clipboard, IME, DnD, a11y adapters, dialogs, printing, tray, notifications, theme) | L-XL | 8-12 |
| M6 Documents | M | 3-5 |
| **Total to Documents identical on Linux and macOS** | | **~41-61** |
| M7 Windows switch + review | M | 2-3 |
| M7 each other office app / calendar / chat / maps | S-M each | 1-3 each |
| M7 drive explorer (96 Windows files, Explorer integration) | XL | 8+ |

### 5.5 Risk register

| Id | Risk | Impact | Mitigation |
|---|---|---|---|
| R1 | Font decision: Segoe/Arial cannot ship; parity needs bundled fonts on Windows too, reversing two owner decisions | Blocks pixel parity | M0 decision first; S1 montages with candidate fonts |
| R2 | Text on Windows will look different from DirectWrite (rasteriser, gamma, hinting, no ClearType) | User-visible change on the main platform | tune gamma/contrast once, owner review in S1/M2, keep D2D as fallback one release |
| R3 | CPU rasterisation cost at 4K / 200 % with full-frame repaint | Sluggish scrolling in Documents/Presentations | tile damage + caches + parallel tiles; measure in S1; optional GPU backend later behind `RasterBackend` |
| R4 | Wayland specifics: no global coordinates, popup constraints, CSD geometry, compositor differences | Menus/tooltips misplaced, DE-specific glitches | xdg_popup with feedback to the host; test GNOME, KDE, Sway; X11 path in parallel |
| R5 | Nested modal loops on macOS / AppKit re-entrancy; splash thread | Hangs or crashes on macOS | S2 proves it early; splash on main thread on macOS |
| R6 | IME quality on X11 (XIM) and Wayland compositors without text-input-v3 | CJK users blocked on some setups | prefer Wayland text-input; IBus/Fcitx D-Bus path as fallback |
| R7 | Re-creating Windows 11 themed parts for the WinForms replicas | Visual drift of replica controls | dump tool + per-part golden comparison against UxTheme renders |
| R8 | Floating-point determinism across x86_64 and aarch64 (libm `powf`, `exp` in gradients/blur/gamma) | Tiny cross-arch pixel differences | own polynomial approximations in the raster core; tolerance policy |
| R9 | 0.x crates (parley, fontique, harfrust, skrifa) API churn | Upgrade cost | pin versions, wrap behind `TextEngine`, upgrade deliberately |
| R10 | Four platform backends to maintain; test matrix GNOME/KDE/XFCE/MATE x X11/Wayland + macOS versions | Ongoing cost | host logic written once; backends thin; CI headless golden tests + periodic live matrix runs |
| R11 | Code-behind with Win32 leaks (`on_message`, `HWND`, `main_window`, chat `WM_COPYDATA`) | "Code-behind unchanged" violated in a few places | typed replacements in the facade; `cfg(windows)` for the remaining Windows-only features |
| R12 | Mica and other DWM effects have no equivalent | Windows-only look differences | parity defined with `Backdrop::None`; solid fallback colours elsewhere |
| R13 | GNOME without tray (SNI) support | Shell/tray features missing on stock GNOME | notifications instead; document the AppIndicator extension |

---

## Appendix A - How the numbers were produced

Run from `C:\kubuno` in Git Bash (read-only):

```bash
# files / lines / windows:: per crate
for d in core/desktop/windows/* core/desktop/common/*; do
  find $d -name '*.rs' | wc -l; find $d -name '*.rs' -exec cat {} + | wc -l
  grep -rl 'windows::' $d --include=*.rs | wc -l; done

# leaked types
grep -rEo 'D2D1_COLOR_F|IDWriteTextFormat|ID2D1Bitmap1|DWRITE_TEXT_ALIGNMENT' --include=*.rs core/desktop/windows | sort | uniq -c

# direct Direct2D/DirectWrite COM calls (approximate)
grep -rcE '\.(Fill|Draw|Create|Push|Pop|SetTransform|BeginDraw|EndDraw|SetWordWrapping|GetMetrics|BeginFigure|AddLine)[A-Za-z0-9]*\(' \
  --include=*.rs core/desktop/windows office/desktop/windows | grep -v ':0$'

# trait usage
grep -rEo '&dyn ([a-z_:]*::)?Canvas' --include=*.rs core/desktop | wc -l
grep -rEo '&(mut )?dyn ([a-z_:]*::)?ControlCanvas' --include=*.rs core/desktop | wc -l

# host API usage
grep -rhoE 'host::[a-z_]+' --include=*.rs core/desktop/windows office/desktop | sort | uniq -c | sort -rn

# window messages handled by the host
grep -Eo '\bWM_[A-Z_]+' core/desktop/windows/kubuno-desktop-controls/src/host/*.rs | sort -u
```

Per-area counts (section 2.3) used one regular expression per area (e.g. IME: `Imm[A-Z]\w+|HIMC|COMPOSITIONFORM`,
clipboard: `OpenClipboard|SetClipboardData|CF_UNICODETEXT|...`); some areas (DWM, print) include a few
false positives from generic names, the file lists in the tables were checked by hand.

## Appendix B - Files to read first when starting the work

- `windows/kubuno-drive-desktop-app-controls/src/canvas.rs` (the trait), `renderer.rs` (the D2D device and text
  formats), `themes/mod.rs`, `themed_icon/mod.rs`.
- `windows/kubuno-desktop-controls/src/control.rs` (`ControlCanvas`), `host/mod.rs`, `host/input.rs`,
  `host/painter.rs`, `host/window_tls.rs`, `system.rs`, `theme.rs`.
- `windows/kubuno-desktop-ui/src/graphics/{mod,display,d2d,fallback}.rs`.
- `office/desktop/windows/kubuno-office-documents/src/platform/*`, `doc/fonts.rs`, `controls/page_canvas.rs`;
  `office/common/core/src/measure.rs`.
- `core/mobile/common/kubuno-mobile-render/src/{lib,view,host}.rs`, `core/mobile/ios/kubuno-mobile-shell-ios`.

**M7 calendar (2026-12-10, first module app on Linux and macOS).** Kubuno Calendar opens its real window on both
systems. Nothing in the framework had to change to run it: the Windows crate held almost no Win32 code, so its views,
controls and resources moved to `calendar/desktop/common/kubuno-calendar-desktop-ui`, run by the Windows, Linux and
macOS entry points through `Application::run` and the portable host (the splash window is skipped off Windows). Verified
live with `KUBUNO_CAPTURE_FRAME`: Linux under Xvfb (X11 backend, Ubuntu) and macOS (arm64, AppKit). On macOS the window
carries the native traffic lights (close x=9, minimise x=32, zoom x=55 pt, 14x14, no Kubuno caption buttons) and the
native menu bar, shown by the new in-process readback `KUBUNO_CAPTURE_NATIVE_CHROME=<dir>` (appkit backend). Not
available there at the time: reminder notifications and the iCalendar file dialogs (since M5 below).

*M7 calendar follow-up (2026-12-10).* On macOS the title band of an app taller than the native 28 pt bar (Calendar's
`Tall` band, 64 DIP) now has the traffic lights centred on its centre line (`Platform::set_native_caption_band`: the
title-bar container is resized to the band and the buttons keep their native x and size; re-applied every frame because
AppKit resets it on resize), and the application menu is named after the app (`Platform::set_app_name`). Measured
with `KUBUNO_CAPTURE_NATIVE_CHROME`: buttons at y = 25 pt in a 64 pt band.

**M7 chat (2026-12-10).** Kubuno Chat opens its real window on Linux and macOS, with the calendar's method: the views, user
controls, message thread and resources moved to `chat/desktop/common/kubuno-chat-desktop-ui` (the only Win32 code left in
it is the `kubuno://` hand-off, `cfg(windows)`), run by the Windows, Linux and macOS entry points; `--text` keeps the text
UI. Built on `desktop-v0.1.11-alpha`, no framework change needed. Verified live with `KUBUNO_CAPTURE_FRAME`: Linux under
Xvfb (X11) and macOS (arm64, AppKit). On macOS `KUBUNO_CAPTURE_NATIVE_CHROME` shows the native traffic lights (x = 9 / 32 /
55 pt, 14x14, y = 25 pt in the 64 pt band, no Kubuno caption buttons) and the native menu bar named "Kubuno Chat". Not
available there at the time (M5 services, below): the `kubuno://` URL handler and single instance, notifications, file dialogs. Note: the
`.kbres` set registers on its first accessor call, so the portable window calls `Resources::app_title()` before building
the view (else the title bar showed the executable name).

**M7 maps (2026-12-10).** Same for Kubuno Maps (`maps/desktop/common/kubuno-maps-desktop-ui`, no Win32 code at all): the
window with the OpenFreeMap tiles (downloaded and cached by `kubuno-maps-desktop-common`) renders on Linux (X11, Xvfb) and
macOS; both read the local zone through `localtime_r`. macOS: same native chrome measurements as Chat, menu bar named
"Kubuno Maps". File dialogs and notifications were not available there at the time (M5 below).

**M5 status (2026-12-10, for `desktop-v0.1.13-alpha`).** The services are behind the existing portable APIs; Windows code is unchanged. New crate `kubuno-desktop-services` (re-exported as `kubuno_desktop::services`), clipboard and URL events in `kubuno-desktop-platform`, `kubuno_desktop::handoff`. Pure D-Bus (zbus 5, blocking) and in-process AppKit: nothing spawns a process, and `ashpd` was not needed.

| Service | Linux | macOS |
|---|---|---|
| Notifications | `org.freedesktop.Notifications` (actions, click and close events); live with a mock daemon (click event received) and with a real daemon (MATE) under Xvfb: delivered. No daemon: logged only | `UNUserNotificationCenter` from a bundle (live: a hand-made, ad-hoc signed `.app` reports `Delivery::System`); unbundled: logged only (`LoggedOnly`, live) |
| File dialogs | xdg-desktop-portal FileChooser; live against a mock portal (open, save, folder, cancel) and the real portal with the GTK backend driven by xdotool (typed path, Escape, save name); no drawn fallback picker | `NSOpenPanel` / `NSSavePanel` modal; live: opened and aborted programmatically (no one to click); picking a file not exercised |
| Clipboard | X11 CLIPBOARD (TARGETS, TIMESTAMP, INCR both ways; live between two processes with 300 B and 3 MB, text/html/png, owner replacement). Wayland `wl_data_device`: compiled and unit-tested only, no compositor available | `NSPasteboard` (live between two processes, 3 MB text, html, png) |
| Theme and accent | portal Settings `color-scheme` and `accent-color`, live `SettingChanged` (mock portal flips dark to light, the app follows) | `NSApp.effectiveAppearance` and `AppleAccentColor`, polled every 2 s; detection live, a change of the system setting not exercised |
| Single instance and `kubuno://` | second launch hands its command line over (flock and socket; tested in-process); chat moved onto it | same, plus `application:openURLs:` live: `open kubuno://...` reaches a running bundle, and a bundle launched from a link receives its URL (queued until the handler exists) |

Findings: a Unix socket path overflowed `sockaddr_un` on macOS (long `$TMPDIR`); the single-instance crate now falls back to a digest name. Text boxes use the system clipboard off Windows (`host::clipboard_*`); `host::wait_for` runs the window loop while a dialog or a clipboard owner answers. Not done: Wayland live test, drawn fallback picker, IME, DnD, tray (StatusNotifierItem), printing (the rest of the M5 line). Scheme registration is packaging (M8): `.desktop` with `MimeType=x-scheme-handler/kubuno;` and `Exec=... %u`, `CFBundleURLTypes` in `Info.plist`.

*M7 chat follow-up (2026-12-10).* Two macOS-only differences found on the first chat capture. (1) The sample's newest
message ends with an emoji: "Apple Color Emoji" (bitmap sbix glyphs, not drawable by the renderer) was in the macOS
system fallback, so it drew nothing and its tall metrics inflated that line (bubble text pushed down, list preview
clipped); it inflated that line (`KUBUNO_FONT_FALLBACK=none` had shown the cause). Fixed in two parts: the renderer now draws the sbix and CBDT bitmap strikes in colour (`kubuno-render-core`'s `render_bitmap`, enabled through its `color-bitmap` feature; strike nearest to the size, scaled into the em box, cached as colour images), so Apple Color Emoji is back in the fallback list; and a colour-font run no longer takes part in the line box when the line has other text. (2) The Mac's visible
screen height (806 pt) is below the 864 pt window (800 + 64 title band), so the window opens clamped; anchors are
defined against the size change and the first layout pass moves nothing, so children anchored to the bottom of a
docked panel kept their design position (the profile button fell out of the window). Apps should dock such controls
(Chat's rail now docks a bottom panel) rather than anchor them inside a docked panel.

**SVG icons and resource variants (2026-12-10, `desktop-v0.1.15-alpha`).** Icons drawn from SVG files or resources no
longer depend on Direct2D's SVG renderer: `kubuno_desktop_raster::svg` (resvg 0.51 over the workspace's tiny-skia 0.12,
no text, no fonts, no decoders, no disk access) renders them on the three systems and for both backends, at the device
pixel size they cover, through the existing `icon_image::rasterize` and its caches. Documents are rendered at twice the
size and averaged up to 1024 px a side: tiny-skia draws a stroke of one device pixel or less as a hairline, without
joins, which left the corners of a 1 px outline three quarters covered. An image resource may hold a drawing per theme
and per size as entries named with qualifiers (`paste.theme-dark`, `paste.size-32`, the way Windows names packaged
resource variants): `kubuno_desktop_resources::variant` picks one, `icon_source::variant` remembers the choice per
icon value, and both painters ask it before drawing, so the caches key on the variant and a theme switch repaints with
the other drawing. The format of `.kbres` is unchanged (plain entries), so the Visual Studio resource editor shows and
edits every variant. Raster image formats (PNG, ICO…) as icons are still Windows-only (WIC).

**M6 Documents (2026-12-10, Kubuno Documents on Linux and macOS).** Built on `desktop-v0.1.13-alpha`. The Windows crate's
window (`.kbview` views, ribbon, page canvas, rulers, document painter, resources) moved to the portable
`office/desktop/common/kubuno-office-documents-ui`; the Windows entry point keeps `main`, the splash screen, the manifest and the
icon, and the Linux and macOS entries run `WindowUi` through the portable host (`--text` keeps the text UI, also used when no
display is reachable). Text was already measured on the portable engine off Windows (`doc/fonts.rs`) and painted through Canvas v2;
what M6 added: the clipboard on the M5 service (private format as `application/x-kubuno-documents-blocks`, HTML, text, PNG and one
copied image file; kept in the process when there is no window system), dates in the local zone and the UI language, and
metric-compatible stand-ins for Arial, Times New Roman, Courier New, Calibri and Cambria when the system lacks them (Liberation,
Croscore, Carlito, Caladea), because without them Linux set those documents in the bundled UI font and broke lines differently.
`KUBUNO_DOC_MEASURE=portable` makes Windows measure with the portable engine (default stays DirectWrite) so the three systems can
be compared with the same shaper. Verified on .220 (Linux, Xvfb, X11) and .23 (macOS arm64), with `office/desktop/common/
kubuno-office-documents-ui/examples/m6_check` (headless layout dump and scripted session): the layout of the six reference
documents (the four templates, `web/basic`, `web/decorations`) is **identical on Windows (DirectWrite and portable) and macOS**,
and on Linux for five of six; `web/basic` differs only by its Georgia line (no Georgia on that machine, set in the UI font). The
scripted session (typing, bold, image insert, undo, undo, redo) gives byte-identical document JSON on the three systems; live,
xdotool typing, Ctrl+B, Ctrl+Z, Ctrl+A/C/V through the system clipboard work on X11. Not done: IME composition and system caret off
Windows (stubs), live clipboard against another application, saving to a real server (the session code is portable and unit-tested
but only a stub was available), captures at scale 2.0 on Linux, Wayland. Framework fix found on the way (in the next tag): on
Linux the system theme was read from the settings portal on the UI thread on the first frame; with a portal that cannot start
(here: the real session bus of .220 from an ssh shell) the window stayed invisible for over 95 s (D-Bus timeouts, twice per key); the
read now has a 1.5 s budget and the portal is left alone for 60 s after a miss (first frame in 3 s). Also noted: on macOS the first
application-menu item takes the window title ("basic - Kubuno Documents") because the portable host names the app after the first window's
title; apps whose title carries the document name should set the app name explicitly.
