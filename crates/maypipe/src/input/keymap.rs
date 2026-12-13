//! macOS virtual key codes → Linux evdev key codes. Both stand for physical positions, independent
//! of the layout.

pub const LEFTCTRL: u32 = 29;
pub const LEFTSHIFT: u32 = 42;
pub const LEFTMETA: u32 = 125;
pub const RIGHTMETA: u32 = 126;
pub const CAPSLOCK: u32 = 58;

#[rustfmt::skip] // a table arranged like the keyboard is easier to check
pub fn to_evdev(mac: u16) -> Option<u32> {
    Some(match mac {
        // Letters
        0x00 => 30, 0x0B => 48, 0x08 => 46, 0x02 => 32, 0x0E => 18, 0x03 => 33,
        0x05 => 34, 0x04 => 35, 0x22 => 23, 0x26 => 36, 0x28 => 37, 0x25 => 38,
        0x2E => 50, 0x2D => 49, 0x1F => 24, 0x23 => 25, 0x0C => 16, 0x0F => 19,
        0x01 => 31, 0x11 => 20, 0x20 => 22, 0x09 => 47, 0x0D => 17, 0x07 => 45,
        0x10 => 21, 0x06 => 44,
        // Number row
        0x12 => 2, 0x13 => 3, 0x14 => 4, 0x15 => 5, 0x17 => 6,
        0x16 => 7, 0x1A => 8, 0x1C => 9, 0x19 => 10, 0x1D => 11,
        // Symbols
        0x1B => 12, 0x18 => 13, 0x21 => 26, 0x1E => 27, 0x2A => 43, 0x29 => 39,
        0x27 => 40, 0x32 => 41, 0x2B => 51, 0x2F => 52, 0x2C => 53, 0x0A => 86,
        // Editing and control
        0x24 => 28, 0x30 => 15, 0x31 => 57, 0x33 => 14, 0x35 => 1, 0x75 => 111,
        0x73 => 102, 0x77 => 107, 0x74 => 104, 0x79 => 109, 0x72 => 110,
        0x7B => 105, 0x7C => 106, 0x7D => 108, 0x7E => 103,
        // Modifiers
        0x37 => LEFTMETA, 0x36 => RIGHTMETA, 0x38 => LEFTSHIFT, 0x3C => 54,
        0x3A => 56, 0x3D => 100, 0x3B => LEFTCTRL, 0x3E => 97, 0x39 => CAPSLOCK,
        // F1-F20
        0x7A => 59, 0x78 => 60, 0x63 => 61, 0x76 => 62, 0x60 => 63, 0x61 => 64,
        0x62 => 65, 0x64 => 66, 0x65 => 67, 0x6D => 68, 0x67 => 87, 0x6F => 88,
        0x69 => 183, 0x6B => 184, 0x71 => 185, 0x6A => 186, 0x40 => 187,
        0x4F => 188, 0x50 => 189, 0x5A => 190,
        // Keypad
        0x52 => 82, 0x53 => 79, 0x54 => 80, 0x55 => 81, 0x56 => 75, 0x57 => 76,
        0x58 => 77, 0x59 => 71, 0x5B => 72, 0x5C => 73, 0x41 => 83, 0x43 => 55,
        0x45 => 78, 0x4B => 98, 0x4C => 96, 0x4E => 74, 0x51 => 117, 0x47 => 69,
        // JIS
        0x5D => 124, 0x5E => 89, 0x66 => 94, 0x68 => 92,
        _ => return None,
    })
}

pub fn is_modifier(evdev: u32) -> bool {
    const RIGHTSHIFT: u32 = 54;
    const LEFTALT: u32 = 56;
    const RIGHTCTRL: u32 = 97;
    const RIGHTALT: u32 = 100;
    [LEFTCTRL, RIGHTCTRL, LEFTSHIFT, RIGHTSHIFT, LEFTALT, RIGHTALT, LEFTMETA, RIGHTMETA].contains(&evdev)
}

/// This modifier's left- or right-specific bit in `NSEvent.modifierFlags`, which tells whether it
/// was pressed or released.
pub fn modifier_device_mask(mac: u16) -> Option<usize> {
    Some(match mac {
        0x3B => 0x0001,
        0x38 => 0x0002,
        0x3C => 0x0004,
        0x37 => 0x0008,
        0x36 => 0x0010,
        0x3A => 0x0020,
        0x3D => 0x0040,
        0x3E => 0x2000,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn no_two_mac_keys_share_an_evdev_code() {
        let mut seen = HashMap::new();
        for mac in 0..=0x7F {
            if let Some(ev) = to_evdev(mac) {
                assert_eq!(seen.insert(ev, mac), None, "duplicate evdev {ev}, mac key code {mac:#x}");
            }
        }
        assert!(seen.len() > 100);
    }

    #[test]
    fn every_modifier_with_a_mask_is_mapped() {
        for mac in 0..=0x7F {
            if modifier_device_mask(mac).is_some() {
                assert!(to_evdev(mac).is_some_and(is_modifier));
            }
        }
    }
}
