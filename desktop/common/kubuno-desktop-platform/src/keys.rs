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
    pub const RWIN: u16 = 0x5C;
    pub const APPS: u16 = 0x5D;
    pub const NUMPAD0: u16 = 0x60;
    pub const MULTIPLY: u16 = 0x6A;
    pub const ADD: u16 = 0x6B;
    pub const SEPARATOR: u16 = 0x6C;
    pub const SUBTRACT: u16 = 0x6D;
    pub const DECIMAL: u16 = 0x6E;
    pub const DIVIDE: u16 = 0x6F;
    pub const F1: u16 = 0x70;
    pub const CLEAR: u16 = 0x0C;
    pub const PAUSE: u16 = 0x13;
    pub const CAPITAL: u16 = 0x14;
    pub const SNAPSHOT: u16 = 0x2C;
    pub const NUMLOCK: u16 = 0x90;
    pub const SCROLL: u16 = 0x91;
    /// `;:` on a US keyboard.
    pub const OEM_1: u16 = 0xBA;
    pub const OEM_PLUS: u16 = 0xBB;
    pub const OEM_COMMA: u16 = 0xBC;
    pub const OEM_MINUS: u16 = 0xBD;
    pub const OEM_PERIOD: u16 = 0xBE;
    /// `/?` on a US keyboard.
    pub const OEM_2: u16 = 0xBF;
    /// `` `~ `` on a US keyboard.
    pub const OEM_3: u16 = 0xC0;
    /// `[{` on a US keyboard.
    pub const OEM_4: u16 = 0xDB;
    /// `\|` on a US keyboard.
    pub const OEM_5: u16 = 0xDC;
    /// `]}` on a US keyboard.
    pub const OEM_6: u16 = 0xDD;
    /// `'"` on a US keyboard.
    pub const OEM_7: u16 = 0xDE;
    /// The extra key of ISO keyboards (`<>` next to the left Shift).
    pub const OEM_102: u16 = 0xE2;
}

/// Maps a non-character xkb keysym (editing, navigation, function, keypad and modifier keys) or
/// a Latin letter or digit to a virtual-key code (0 when unmapped).
pub fn vk_from_keysym(sym: u32) -> u16 {
    match sym {
        0xff08 => vk::BACK,
        0xff09 | 0xfe20 => vk::TAB,
        0xff0d | 0xff8d => vk::RETURN,
        0xff1b => vk::ESCAPE,
        0x0020 | 0xff80 => vk::SPACE,
        0xff55 | 0xff9a => vk::PRIOR,
        0xff56 | 0xff9b => vk::NEXT,
        0xff57 | 0xff9c => vk::END,
        0xff50 | 0xff95 => vk::HOME,
        0xff51 | 0xff96 => vk::LEFT,
        0xff52 | 0xff97 => vk::UP,
        0xff53 | 0xff98 => vk::RIGHT,
        0xff54 | 0xff99 => vk::DOWN,
        0xff63 | 0xff9e => vk::INSERT,
        0xffff | 0xff9f => vk::DELETE,
        0xff9d | 0xff0b => vk::CLEAR,
        0xff13 => vk::PAUSE,
        0xff14 => vk::SCROLL,
        0xff61 | 0xff15 => vk::SNAPSHOT,
        0xffe5 => vk::CAPITAL,
        0xff7f => vk::NUMLOCK,
        0xff67 => vk::APPS,
        0xffe1 | 0xffe2 => vk::SHIFT,
        0xffe3 | 0xffe4 => vk::CONTROL,
        // Alt, AltGr (Windows reports AltGr as Ctrl+Alt; the key itself is VK_MENU).
        0xffe9 | 0xffea | 0xfe03 => vk::MENU,
        0xffeb | 0xffe7 => vk::LWIN,
        0xffec | 0xffe8 => vk::RWIN,
        // F1..F24.
        0xffbe..=0xffd5 => vk::F1 + (sym - 0xffbe) as u16,
        // Keypad with Num Lock on.
        0xffb0..=0xffb9 => vk::NUMPAD0 + (sym - 0xffb0) as u16,
        0xffaa => vk::MULTIPLY,
        0xffab => vk::ADD,
        0xffac => vk::SEPARATOR,
        0xffad => vk::SUBTRACT,
        0xffae => vk::DECIMAL,
        0xffaf => vk::DIVIDE,
        0x30..=0x39 => sym as u16,
        0x41..=0x5a => sym as u16,
        0x61..=0x7a => (sym - 0x20) as u16,
        _ => 0,
    }
}

/// The OEM virtual key of an ASCII punctuation keysym, with the meanings of a US keyboard.
fn vk_from_punctuation(sym: u32) -> u16 {
    match sym {
        0x3b | 0x3a => vk::OEM_1,
        0x3d | 0x2b => vk::OEM_PLUS,
        0x2c => vk::OEM_COMMA,
        0x2d | 0x5f => vk::OEM_MINUS,
        0x2e => vk::OEM_PERIOD,
        0x2f | 0x3f => vk::OEM_2,
        0x60 | 0x7e => vk::OEM_3,
        0x5b | 0x7b => vk::OEM_4,
        0x5c | 0x7c => vk::OEM_5,
        0x5d | 0x7d => vk::OEM_6,
        0x27 | 0x22 => vk::OEM_7,
        0x3c | 0x3e => vk::OEM_102,
        _ => 0,
    }
}

/// The virtual key of a physical key from its Linux evdev code, as on a US keyboard: the
/// fallback for keys whose symbols say nothing (dead keys, non-Latin layouts).
pub fn vk_from_evdev(code: u32) -> u16 {
    const LETTERS: [(u32, u8); 26] = [
        (30, b'A'), (48, b'B'), (46, b'C'), (32, b'D'), (18, b'E'), (33, b'F'), (34, b'G'), (35, b'H'), (23, b'I'), (36, b'J'), (37, b'K'),
        (38, b'L'), (50, b'M'), (49, b'N'), (24, b'O'), (25, b'P'), (16, b'Q'), (19, b'R'), (31, b'S'), (20, b'T'), (22, b'U'), (47, b'V'),
        (17, b'W'), (45, b'X'), (21, b'Y'), (44, b'Z'),
    ];
    if let Some((_, c)) = LETTERS.iter().find(|(k, _)| *k == code) {
        return *c as u16;
    }
    match code {
        1 => vk::ESCAPE,
        2..=10 => vk::KEY_0 + (code - 1) as u16,
        11 => vk::KEY_0,
        12 => vk::OEM_MINUS,
        13 => vk::OEM_PLUS,
        14 => vk::BACK,
        15 => vk::TAB,
        26 => vk::OEM_4,
        27 => vk::OEM_6,
        28 | 96 => vk::RETURN,
        29 | 97 => vk::CONTROL,
        39 => vk::OEM_1,
        40 => vk::OEM_7,
        41 => vk::OEM_3,
        42 | 54 => vk::SHIFT,
        43 => vk::OEM_5,
        51 => vk::OEM_COMMA,
        52 => vk::OEM_PERIOD,
        53 => vk::OEM_2,
        55 => vk::MULTIPLY,
        56 | 100 => vk::MENU,
        57 => vk::SPACE,
        58 => vk::CAPITAL,
        59..=68 => vk::F1 + (code - 59) as u16,
        69 => vk::NUMLOCK,
        70 => vk::SCROLL,
        71 => vk::NUMPAD0 + 7,
        72 => vk::NUMPAD0 + 8,
        73 => vk::NUMPAD0 + 9,
        74 => vk::SUBTRACT,
        75 => vk::NUMPAD0 + 4,
        76 => vk::NUMPAD0 + 5,
        77 => vk::NUMPAD0 + 6,
        78 => vk::ADD,
        79 => vk::NUMPAD0 + 1,
        80 => vk::NUMPAD0 + 2,
        81 => vk::NUMPAD0 + 3,
        82 => vk::NUMPAD0,
        83 => vk::DECIMAL,
        86 => vk::OEM_102,
        87 => vk::F1 + 10,
        88 => vk::F1 + 11,
        98 => vk::DIVIDE,
        99 => vk::SNAPSHOT,
        102 => vk::HOME,
        103 => vk::UP,
        104 => vk::PRIOR,
        105 => vk::LEFT,
        106 => vk::RIGHT,
        107 => vk::END,
        108 => vk::DOWN,
        109 => vk::NEXT,
        110 => vk::INSERT,
        111 => vk::DELETE,
        119 => vk::PAUSE,
        125 => vk::LWIN,
        126 => vk::RWIN,
        127 => vk::APPS,
        183..=194 => vk::F1 + 12 + (code - 183) as u16,
        _ => 0,
    }
}

/// The virtual key of a key event, the way Windows assigns them: named keys by their symbol;
/// letters by the letter the layout puts on the key (AZERTY's `A` key is `VK_A`); the digit row
/// by its digit even where the digit needs Shift (AZERTY); punctuation by its US meaning; else
/// by the key's position (`evdev`). `sym` is the symbol produced, `base` and `shifted` the
/// key's level-1 and level-2 symbols (0 when unknown).
pub fn vk_for_key(sym: u32, base: u32, shifted: u32, evdev: u32) -> u16 {
    let named = |s: u32| if s >= 0xfe00 { vk_from_keysym(s) } else { 0 };
    let latin = |s: u32| match s {
        0x41..=0x5a => s as u16,
        0x61..=0x7a => (s - 0x20) as u16,
        _ => 0,
    };
    let digit = |s: u32| if (0x30..=0x39).contains(&s) { s as u16 } else { 0 };
    // Keypad keys change meaning with Num Lock: the produced symbol decides.
    let candidates = [named(sym), latin(base), latin(sym), digit(base), digit(shifted), digit(sym), if sym == 0x20 { vk::SPACE } else { 0 }];
    if let Some(v) = candidates.into_iter().find(|v| *v != 0) {
        return v;
    }
    let by_position = vk_from_evdev(evdev);
    // Punctuation: the US meaning of the unshifted symbol, unless the key position says it is
    // a letter or digit key (a non-Latin layout).
    match vk_from_punctuation(base) {
        0 => match vk_from_punctuation(sym) {
            0 => by_position,
            v => v,
        },
        v => v,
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
        // Help (where Insert is on PC keyboards) and forward delete.
        0x72 => vk::INSERT,
        0x75 => vk::DELETE,
        0x38 | 0x3C => vk::SHIFT,
        // Decision D4: Command is the Ctrl key of the framework, Control its meta key (as the
        // modifiers of the events report them).
        0x37 | 0x36 => vk::CONTROL,
        0x3B | 0x3E => vk::LWIN,
        0x3A | 0x3D => vk::MENU,
        // VK_CAPITAL.
        0x39 => 0x14,
        0x7A => vk::F1,
        0x78 => vk::F1 + 1,
        0x63 => vk::F1 + 2,
        0x76 => vk::F1 + 3,
        0x60 => vk::F1 + 4,
        0x61 => vk::F1 + 5,
        0x62 => vk::F1 + 6,
        0x64 => vk::F1 + 7,
        0x65 => vk::F1 + 8,
        0x6D => vk::F1 + 9,
        0x67 => vk::F1 + 10,
        0x6F => vk::F1 + 11,
        // Punctuation by physical position (US layout), as the VK_OEM_* codes of Windows.
        0x29 => 0xBA, // ; :
        0x18 => 0xBB, // = +
        0x2B => 0xBC, // , <
        0x1B => 0xBD, // - _
        0x2F => 0xBE, // . >
        0x2C => 0xBF, // / ?
        0x32 => 0xC0, // ` ~
        0x21 => 0xDB, // [ {
        0x2A => 0xDC, // \ |
        0x1E => 0xDD, // ] }
        0x27 => 0xDE, // ' "
        0x0A => 0xC0, // the ISO key left of 1 (where ` ~ is on ANSI keyboards)
        // Keypad: VK_NUMPAD0..9, VK_MULTIPLY, VK_ADD, VK_SUBTRACT, VK_DECIMAL, VK_DIVIDE.
        0x52..=0x59 => 0x60 + (code - 0x52),
        0x5B => 0x68,
        0x5C => 0x69,
        0x43 => 0x6A,
        0x45 => 0x6B,
        0x4E => 0x6D,
        0x41 => 0x6E,
        0x4B => 0x6F,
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
        assert_eq!(vk_from_keysym(0xffd5), vk::F1 + 23);
        assert_eq!(vk_from_keysym(0xffb5), vk::NUMPAD0 + 5);
        assert_eq!(vk_from_mac_keycode(0x00), vk::KEY_A);
        assert_eq!(vk_from_mac_keycode(0x33), vk::BACK);
    }

    #[test]
    fn keys_map_like_windows() {
        // US: Shift+1 gives '!', still VK_1; Shift+a gives 'A'.
        assert_eq!(vk_for_key(0x21, 0x31, 0x21, 2), vk::KEY_0 + 1);
        assert_eq!(vk_for_key(0x41, 0x61, 0x41, 30), vk::KEY_A);
        // AZERTY: the key at US 'Q' gives 'a' -> VK_A; the digit row gives '&' unshifted, '1'
        // shifted -> VK_1; the dead circumflex falls back to its position (US '[').
        assert_eq!(vk_for_key(0x61, 0x61, 0x41, 16), vk::KEY_A);
        assert_eq!(vk_for_key(0x26, 0x26, 0x31, 2), vk::KEY_0 + 1);
        assert_eq!(vk_for_key(0xfe52, 0xfe52, 0xfe57, 26), vk::OEM_4);
        // Punctuation by US meaning, keypad by the produced symbol.
        assert_eq!(vk_for_key(0x2c, 0x2c, 0x3c, 51), vk::OEM_COMMA);
        assert_eq!(vk_for_key(0xffb7, 0xff95, 0xffb7, 71), vk::NUMPAD0 + 7);
        assert_eq!(vk_for_key(0xff95, 0xff95, 0xffb7, 71), vk::HOME);
        // Russian layout: Cyrillic letters fall back to the position.
        assert_eq!(vk_for_key(0x6c6, 0x6c6, 0x6e6, 30), vk::KEY_A);
        assert_eq!(vk_for_key(0xff0d, 0xff0d, 0, 28), vk::RETURN);
    }

    #[test]
    fn mac_keycodes_map_to_vk() {
        // D4: Command keys are Ctrl, Control keys the meta (Windows) key.
        assert_eq!(vk_from_mac_keycode(0x37), vk::CONTROL);
        assert_eq!(vk_from_mac_keycode(0x3B), vk::LWIN);
        assert_eq!(vk_from_mac_keycode(0x6F), vk::F1 + 11);
        assert_eq!(vk_from_mac_keycode(0x1B), 0xBD);
        assert_eq!(vk_from_mac_keycode(0x52), 0x60);
        assert_eq!(vk_from_mac_keycode(0x5C), 0x69);
    }
}
