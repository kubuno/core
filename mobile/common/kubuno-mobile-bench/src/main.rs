//! The bench of the core's own screens: the shared sign-in and the renderer's sample. A module's screens are benched
//! by a driver that lists them (see `README.md`).

use kubuno_mobile_bench::{main_with, CountingAlloc, Screen};

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

/// The sign-in flow as an app starts it (its data context: app name, last server, step).
fn signin_setup() {
    kubuno_mobile_signin::start("Kubuno", |_| {});
}

fn no_setup() {}

fn main() {
    let screens = vec![
        Screen::new("signin", "server", kubuno_mobile_signin::SERVER, signin_setup).typing("signin_server_url"),
        Screen::new("signin", "login", kubuno_mobile_signin::LOGIN, signin_setup).typing("signin_login"),
        Screen::new("signin", "totp", kubuno_mobile_signin::TOTP, signin_setup),
        Screen::new("core", "sample", kubuno_mobile_render::SAMPLE_KBVIEW, no_setup),
    ];
    std::process::exit(main_with(screens));
}
