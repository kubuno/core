//! `AppleInterfaceStyle` and `NSApp.effectiveAppearance` for the mode, `NSColor.controlAccentColor` for the accent.

use objc2::rc::Retained;
use objc2::MainThreadMarker;
use objc2_app_kit::{NSApplication, NSColor, NSColorSpace};
use objc2_foundation::{NSArray, NSString, NSUserDefaults};

use super::SystemTheme;

fn dark() -> bool {
    // The global preference the system keeps (`Dark`, absent in light mode) is the one that is always current,
    // also before the application has finished launching and when the appearance is switched automatically.
    let preference = NSUserDefaults::standardUserDefaults().stringForKey(&NSString::from_str("AppleInterfaceStyle")).is_some_and(|s| s.to_string() == "Dark");
    if preference {
        return true;
    }
    if let Some(mtm) = MainThreadMarker::new() {
        let app = NSApplication::sharedApplication(mtm);
        let names: Retained<NSArray<NSString>> = NSArray::from_retained_slice(&[NSString::from_str("NSAppearanceNameAqua"), NSString::from_str("NSAppearanceNameDarkAqua")]);
        if let Some(best) = app.effectiveAppearance().bestMatchFromAppearancesWithNames(&names) {
            return best.to_string() == "NSAppearanceNameDarkAqua";
        }
    }
    false
}

fn accent() -> Option<[u8; 3]> {
    // "Multicolour" (the default) is no choice of the user: the key is absent, and the application keeps its own accent.
    NSUserDefaults::standardUserDefaults().objectForKey(&NSString::from_str("AppleAccentColor"))?;
    let color = NSColor::controlAccentColor();
    let srgb = color.colorUsingColorSpace(&NSColorSpace::sRGBColorSpace())?;
    let byte = |c: f64| (c.clamp(0.0, 1.0) * 255.0).round() as u8;
    Some([byte(srgb.redComponent()), byte(srgb.greenComponent()), byte(srgb.blueComponent())])
}

pub(super) fn detect() -> Option<SystemTheme> {
    Some(SystemTheme { dark: dark(), accent: accent() })
}
