//! The splash screens of the Kubuno desktop apps.
//!
//! * `cargo run -p kubuno-desktop-ui --example splash -- drive` shows Drive's splash over a simulated
//!   start-up, then a stand-in main window it fades into (`kubuno`, `drive`, `chat`,
//!   `documents`); `--exit-after <ms>` closes the stand-in window by itself.
//! * `cargo run -p kubuno-desktop-ui --example splash -- --still <dir>` renders every artwork at 100, 125,
//!   150, 175 and 200 % into `<dir>\<artwork>-<percent>.bmp`, over a neutral desktop.

#[cfg(windows)]
mod win32;

#[cfg(windows)]
fn main() {
    win32::main();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("the splash example opens Win32 windows: Windows only for now");
}
