//! Key codes: the framework speaks Windows virtual-key codes (`host::vk`), so every backend maps
//! its native codes (xkb keysyms, macOS `kVK_*`, winit `KeyCode`) to these values.

pub mod vk {
    pub const BACK: u16 = 0x08;
    pub const TAB: u16 = 0x09;
    pub const RETURN: u16 = 0x0D;
    pub const SHIFT: u16 = 0x10;
    pub const CONTROL: u16 = 0x11;
    pub const MENU: u16 = 0x12;
    pub const ESCAPE: u16 = 0x1B;
    pub const SPACE: u16 = 0x20;
    pub const PRIOR: u16 = 0x21;
    pub const NEXT: u16 = 0x22;
    pub const END: u16 = 0x23;
    pub const HOME: u16 = 0x24;
    pub const LEFT: u16 = 0x25;
    pub const UP: u16 = 0x26;
    pub const RIGHT: u16 = 0x27;
    pub const DOWN: u16 = 0x28;
    pub const INSERT: u16 = 0x2D;
    pub const DELETE: u16 = 0x2E;
    /// `0`..`9` are 0x30..0x39, `A`..`Z` are 0x41..0x5A.
    pub const KEY_0: u16 = 0x30;
    pub const KEY_A: u16 = 0x41;
    pub const LWIN: u16 = 0x5B;
    pub const F1: u16 = 0x70;
}

/// Maps an X11/xkb keysym to a virtual-key code (0 when unmapped). Shared by the X11 and Wayland
/// backends (both get keysyms from xkbcommon).
pub fn vk_from_keysym(sym: u32) -> u16 {
    match sym {
        0xff08 => vk::BACK,
        0xff09 | 0xfe20 => vk::TAB,
        0xff0d | 0xff8d => vk::RETURN,
        0xff1b => vk::ESCAPE,
        0x0020 => vk::SPACE,
        0xff55 => vk::PRIOR,
        0xff56 => vk::NEXT,
        0xff57 => vk::END,
        0xff50 => vk::HOME,
        0xff51 => vk::LEFT,
        0xff52 => vk::UP,
        0xff53 => vk::RIGHT,
        0xff54 => vk::DOWN,
        0xff63 => vk::INSERT,
        0xffff => vk::DELETE,
        0xffe1 | 0xffe2 => vk::SHIFT,
        0xffe3 | 0xffe4 => vk::CONTROL,
        0xffe9 | 0xffea => vk::MENU,
        0xffeb | 0xffec => vk::LWIN,
        0xffbe..=0xffc9 => vk::F1 + (sym - 0xffbe) as u16,
        0x30..=0x39 => sym as u16,
        0x41..=0x5a => sym as u16,
        0x61..=0x7a => (sym - 0x20) as u16,
        _ => 0,
    }
}

/// Maps a macOS virtual key code (`kVK_*`, layout independent) to a virtual-key code.
pub fn vk_from_mac_keycode(code: u16) -> u16 {
    // ANSI letters and digits by physical position.
    const LETTERS: [(u16, u8); 36] = [
        (0x00, b'A'), (0x0B, b'B'), (0x08, b'C'), (0x02, b'D'), (0x0E, b'E'), (0x03, b'F'), (0x05, b'G'),
        (0x04, b'H'), (0x22, b'I'), (0x26, b'J'), (0x28, b'K'), (0x25, b'L'), (0x2E, b'M'), (0x2D, b'N'),
        (0x1F, b'O'), (0x23, b'P'), (0x0C, b'Q'), (0x0F, b'R'), (0x01, b'S'), (0x11, b'T'), (0x20, b'U'),
        (0x09, b'V'), (0x0D, b'W'), (0x07, b'X'), (0x10, b'Y'), (0x06, b'Z'), (0x1D, b'0'), (0x12, b'1'),
        (0x13, b'2'), (0x14, b'3'), (0x15, b'4'), (0x17, b'5'), (0x16, b'6'), (0x1A, b'7'), (0x1C, b'8'),
        (0x19, b'9'),
    ];
    if let Some((_, c)) = LETTERS.iter().find(|(k, _)| *k == code) {
        return *c as u16;
    }
    match code {
        0x33 => vk::BACK,
        0x30 => vk::TAB,
        0x24 | 0x4C => vk::RETURN,
        0x35 => vk::ESCAPE,
        0x31 => vk::SPACE,
        0x74 => vk::PRIOR,
        0x79 => vk::NEXT,
        0x77 => vk::END,
        0x73 => vk::HOME,
        0x7B => vk::LEFT,
        0x7E => vk::UP,
        0x7C => vk::RIGHT,
        0x7D => vk::DOWN,
        0x75 => vk::DELETE,
        0x38 | 0x3C => vk::SHIFT,
        0x3B | 0x3E => vk::CONTROL,
        0x3A | 0x3D => vk::MENU,
        0x37 | 0x36 => vk::LWIN,
        0x7A => vk::F1,
        0x78 => vk::F1 + 1,
        0x63 => vk::F1 + 2,
        0x76 => vk::F1 + 3,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keysyms_map_to_vk() {
        assert_eq!(vk_from_keysym(0x61), vk::KEY_A);
        assert_eq!(vk_from_keysym(0x5a), vk::KEY_A + 25);
        assert_eq!(vk_from_keysym(0xff51), vk::LEFT);
        assert_eq!(vk_from_keysym(0xffc9), vk::F1 + 11);
        assert_eq!(vk_from_mac_keycode(0x00), vk::KEY_A);
        assert_eq!(vk_from_mac_keycode(0x33), vk::BACK);
    }
}
