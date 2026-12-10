//! Live checks of the M5 platform services (PORTABLE-DESKTOP.md 4.9). Each mode prints `OK ...` or `FAIL ...`
//! lines and exits non-zero on a failure.
//!
//! ```text
//! m5-check clip-serve <bytes>     own the clipboard (text of <bytes> bytes, html, png) and serve it for 20 s
//! m5-check clip-read <bytes>      read the clipboard another process owns and compare it
//! m5-check clip-roundtrip         write then read in this process
//! m5-check notify                 send a notification and print its events for 3 s
//! m5-check dialog open|save|folder   ask the system dialog
//! m5-check theme [seconds]        print the system theme, then follow its changes
//! m5-check url [seconds]          print the URLs the system opens in this process
//! ```

use std::time::{Duration, Instant};

use kubuno_desktop_platform::clipboard::{HTML, PNG, TEXT};
use kubuno_desktop_platform::{ClipboardItem, Platform, WindowSpec};

/// The deterministic payload of a given size, so the reader can verify it without a channel to the writer.
fn payload(bytes: usize) -> String {
    let unit = "kubuno-m5-\u{e9}\u{4e16}-";
    let mut s = String::with_capacity(bytes + 16);
    while s.len() < bytes {
        s.push_str(unit);
    }
    s
}

const PNG_BYTES: &[u8] = &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3, 4, 5, 6, 7, 8];

fn platform() -> Platform {
    let p = Platform::new().unwrap_or_else(|e| {
        println!("FAIL no window system: {e}");
        std::process::exit(2);
    });
    p.create_window(&WindowSpec::new("m5-check", 200.0, 100.0), |_, _| {}).expect("a window");
    println!("backend {}", p.backend_name());
    p
}

fn check(ok: bool, what: &str) -> bool {
    println!("{} {what}", if ok { "OK  " } else { "FAIL" });
    ok
}


/// macOS: aborts the modal panel after `secs` seconds (nobody is there to press Cancel): the abort is queued on the
/// main queue, which AppKit's modal loop keeps serving.
#[cfg(target_os = "macos")]
fn abort_modal_after(secs: u64) {
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(secs));
        dispatch2::DispatchQueue::main().exec_async(|| {
            if let Some(mtm) = objc2::MainThreadMarker::new() {
                objc2_app_kit::NSApplication::sharedApplication(mtm).abortModal();
                println!("(the panel was aborted by the test)");
            }
        });
    });
}

#[cfg(not(target_os = "macos"))]
fn abort_modal_after(_secs: u64) {}
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // A bundle launched by LaunchServices for a link has no arguments: it listens for URLs.
    let mode = args.first().map(String::as_str).filter(|m| !m.is_empty()).unwrap_or("url");
    let n: usize = args.get(1).and_then(|v| v.parse().ok()).unwrap_or(1000);
    let ok = match mode {
        "clip-serve" => {
            let p = platform();
            let text = payload(n);
            let written = p.clipboard_write(&[ClipboardItem::text(&text), ClipboardItem::html("<b>kubuno</b>"), ClipboardItem::png(PNG_BYTES.to_vec())]);
            println!("{}", if written { "READY" } else { "NOT-WRITTEN" });
            let until = Instant::now() + Duration::from_secs(20);
            p.run_until(|| Instant::now() >= until);
            written
        }
        "clip-read" => {
            let p = platform();
            let formats = p.clipboard_formats();
            println!("formats {formats:?}");
            let want = payload(n);
            let mut all = check(formats.iter().any(|f| f == TEXT), "the clipboard offers text");
            let text = p.clipboard_read(TEXT).map(|b| String::from_utf8_lossy(&b).into_owned());
            all &= check(text.as_deref().map(|t| t.len()) == Some(want.len()), &format!("text length {} == {}", text.as_ref().map_or(0, String::len), want.len()));
            all &= check(text.as_deref() == Some(want.as_str()), "text content identical");
            all &= check(p.clipboard_read(HTML).as_deref() == Some(&b"<b>kubuno</b>"[..]), "html");
            all &= check(p.clipboard_read(PNG).as_deref() == Some(PNG_BYTES), "png");
            all &= check(p.clipboard_read("application/x-nothing").is_none(), "an absent format reads as none");
            all
        }
        "clip-roundtrip" => {
            let p = platform();
            let w = p.clipboard_write(&[ClipboardItem::text("round trip")]);
            let r = p.clipboard_read(TEXT);
            check(w, "write") & check(r.as_deref() == Some(&b"round trip"[..]), "read back")
        }
        "notify" => {
            use kubuno_desktop_services::notify::{Action, Notification};
            let mut note = Notification::new("Kubuno M5", "Reminder", "Stand-up <now> & coffee");
            note.actions = vec![Action { id: "snooze".into(), label: "Snooze".into() }];
            note.desktop_entry = Some("kubuno-m5".into());
            let r = kubuno_desktop_services::notify::notify(&note, |e| println!("EVENT {e:?}"));
            println!("delivery {r:?}");
            std::thread::sleep(Duration::from_secs(3));
            r.is_ok()
        }
        "dialog" => {
            use kubuno_desktop_services::dialogs::{self, FileFilter, FolderSpec, OpenSpec, SaveSpec};
            let wake: dialogs::Wake = std::sync::Arc::new(|| {});
            let filters = vec![FileFilter::from_pattern_list("Calendars (*.ics)", "*.ics")];
            let which = args.get(1).map(String::as_str).unwrap_or("open");
            if std::env::var_os("M5_ABORT_PANEL").is_some() {
                abort_modal_after(4);
            }
            let started = Instant::now();
            let show = |r: &dyn std::fmt::Debug| println!("answer {r:?} after {:?}", started.elapsed());
            match which {
                "open" => {
                    let p = dialogs::open_files(OpenSpec { title: "Import".into(), multiple: true, filters, initial_dir: None }, wake);
                    while !p.is_done() {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    let a = p.take();
                    show(&a);
                    a.is_some()
                }
                "save" => {
                    let p = dialogs::save_file(SaveSpec { title: "Export".into(), filters, file_name: "agenda".into(), default_ext: Some("ics".into()), initial_dir: None }, wake);
                    while !p.is_done() {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    let a = p.take();
                    show(&a);
                    a.is_some()
                }
                _ => {
                    let p = dialogs::pick_folder(FolderSpec { title: "Folder".into(), initial_dir: None }, wake);
                    while !p.is_done() {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    let a = p.take();
                    show(&a);
                    a.is_some()
                }
            }
        }
        "theme" => {
            use kubuno_desktop_services::theme;
            let secs: u64 = args.get(1).and_then(|v| v.parse().ok()).unwrap_or(0);
            println!("theme {:?}", theme::detect());
            let watching = theme::start_watching();
            println!("watching {watching}");
            let mut last = theme::generation();
            let until = Instant::now() + Duration::from_secs(secs);
            while Instant::now() < until {
                std::thread::sleep(Duration::from_millis(200));
                if theme::generation() != last {
                    last = theme::generation();
                    println!("CHANGED {:?}", theme::detect());
                }
            }
            theme::detect().is_some()
        }
        "url" => {
            let p = platform();
            kubuno_desktop_platform::url_events::set_open_url_handler(|u| println!("URL {u}"));
            let secs: u64 = args.get(1).and_then(|v| v.parse().ok()).unwrap_or(10);
            let until = Instant::now() + Duration::from_secs(secs);
            p.run_until(|| Instant::now() >= until);
            true
        }
        other => {
            println!("unknown mode '{other}'");
            false
        }
    };
    std::process::exit(if ok { 0 } else { 1 });
}
