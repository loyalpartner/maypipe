//! Reads the Mac's current keyboard layout and builds an equivalent XKB keymap, so that typing
//! works the same on the remote side.

use std::{collections::HashMap, ffi::c_void, fmt::Write};

use objc2_core_foundation::{CFData, CFRetained, CFString, CFType};

use crate::input::keymap::to_evdev;

#[link(name = "Carbon", kind = "framework")]
extern "C" {
    static kTISPropertyUnicodeKeyLayoutData: &'static CFString;
    fn TISCopyCurrentKeyboardLayoutInputSource() -> Option<std::ptr::NonNull<CFType>>;
    fn TISGetInputSourceProperty(source: &CFType, key: &CFString) -> *const c_void;
    fn LMGetKbdType() -> u8;
    fn UCKeyTranslate(
        layout: *const u8,
        key: u16,
        action: u16,
        modifiers: u32,
        keyboard_type: u32,
        options: u32,
        dead_key_state: *mut u32,
        max_len: usize,
        len: *mut usize,
        out: *mut u16,
    ) -> i32;
}

const SHIFT: u32 = 0x02;
const SPACE: u16 = 0x31;

/// What a key produces at one level (with or without Shift).
#[derive(Clone, Copy, Debug, PartialEq)]
enum Symbol {
    Char(char),
    /// A dead key, with the symbol it shows on its own, such as ´.
    Dead(char),
}

pub struct Layout {
    /// Character → Mac key code (without Shift), for looking up shortcuts.
    keys: HashMap<char, u16>,
    pub keymap: String,
}

impl Layout {
    /// Must be called on the main thread. With an input method active, this is the keyboard layout
    /// underneath it.
    pub fn current() -> Option<Self> {
        let source = unsafe { CFRetained::from_raw(TISCopyCurrentKeyboardLayoutInputSource()?) };
        let data = unsafe {
            TISGetInputSourceProperty(&source, kTISPropertyUnicodeKeyLayoutData).cast::<CFData>().as_ref()?
        };
        Some(Self::from_symbols(|key, shift| unsafe {
            translate(data.byte_ptr(), key, if shift { SHIFT } else { 0 })
        }))
    }

    fn from_symbols(symbol: impl Fn(u16, bool) -> Option<Symbol>) -> Self {
        let mut keys = HashMap::new();
        let mut symbols = String::new();
        for mac in 0..0x7F {
            let Some(name) = to_evdev(mac).and_then(xkb_name) else { continue };
            let Some(plain) = symbol(mac, false) else { continue };
            let shifted = symbol(mac, true).unwrap_or(plain);
            if let Symbol::Char(c) = plain {
                keys.entry(c).or_insert(mac);
            }
            let _ = writeln!(symbols, "key <{name}> {{ [ {}, {} ] }};", keysym(plain), keysym(shifted));
        }
        let keymap = format!(
            "xkb_keymap {{\n\
             xkb_keycodes {{ include \"evdev+aliases(qwerty)\" }};\n\
             xkb_types {{ include \"complete\" }};\n\
             xkb_compat {{ include \"complete\" }};\n\
             xkb_symbols {{ include \"pc+us+inet(evdev)\"\n{symbols}}};\n}};\n"
        );
        Self { keys, keymap }
    }

    pub fn key_for(&self, c: char) -> Option<u16> {
        self.keys.get(&c).copied()
    }
}

unsafe fn translate(layout: *const u8, key: u16, modifiers: u32) -> Option<Symbol> {
    let mut dead = 0u32;
    let mut press = |key, modifiers| {
        let (mut len, mut out) = (0usize, [0u16; 8]);
        let keyboard = unsafe { LMGetKbdType() } as u32;
        let status = unsafe {
            UCKeyTranslate(
                layout,
                key,
                0,
                modifiers,
                keyboard,
                0,
                &mut dead,
                out.len(),
                &mut len,
                out.as_mut_ptr(),
            )
        };
        let text = String::from_utf16(out.get(..len)?).ok()?;
        (status == 0).then(|| text.chars().next())
    };
    match press(key, modifiers)? {
        Some(c) => (!c.is_control()).then_some(Symbol::Char(c)),
        // No output means a dead key; adding a space gives the symbol itself.
        None => press(SPACE, 0)?.map(Symbol::Dead),
    }
}

fn keysym(symbol: Symbol) -> String {
    let c = match symbol {
        Symbol::Char(c) => c,
        Symbol::Dead(c) => {
            let name = match c {
                '`' => "dead_grave",
                '´' | '\'' => "dead_acute",
                '^' | 'ˆ' => "dead_circumflex",
                '~' | '˜' => "dead_tilde",
                '¨' | '"' => "dead_diaeresis",
                '¯' => "dead_macron",
                '˘' => "dead_breve",
                '˙' => "dead_abovedot",
                '˚' | '°' => "dead_abovering",
                '¸' => "dead_cedilla",
                '˛' => "dead_ogonek",
                'ˇ' => "dead_caron",
                '˝' => "dead_doubleacute",
                _ => "",
            };
            if !name.is_empty() {
                return name.into();
            }
            c
        }
    };
    format!("U{:04X}", c as u32)
}

/// XKB names of the keys that vary with the layout (letters, digits, symbols).
fn xkb_name(evdev: u32) -> Option<String> {
    Some(match evdev {
        2..=13 => format!("AE{:02}", evdev - 1),
        16..=27 => format!("AD{:02}", evdev - 15),
        30..=40 => format!("AC{:02}", evdev - 29),
        44..=53 => format!("AB{:02}", evdev - 43),
        41 => "TLDE".into(),
        43 => "BKSL".into(),
        86 => "LSGT".into(),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::input::keyboard::xkb;

    /// Takes the given layout from the system without changing the user's settings.
    fn apple(id: &str) -> Layout {
        use objc2_core_foundation::{CFArray, CFDictionary};
        extern "C" {
            static kTISPropertyInputSourceID: &'static CFString;
            fn TISCreateInputSourceList(p: &CFDictionary, all: bool) -> Option<std::ptr::NonNull<CFArray>>;
        }
        unsafe {
            let id = CFString::from_str(id);
            let filter = CFDictionary::from_slices(&[kTISPropertyInputSourceID], &[&*id]);
            let list = TISCreateInputSourceList(filter.as_opaque(), true).expect("layout not found");
            let list = CFRetained::from_raw(list);
            assert!(list.count() > 0);
            let source = &*list.value_at_index(0).cast::<CFType>();
            let data = &*TISGetInputSourceProperty(source, kTISPropertyUnicodeKeyLayoutData).cast::<CFData>();
            Layout::from_symbols(|k, s| translate(data.byte_ptr(), k, if s { SHIFT } else { 0 }))
        }
    }

    fn type_keys(layout: &Layout, keys: &[u16], shift: bool) -> String {
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let map = xkb::Keymap::new_from_string(
            &ctx,
            layout.keymap.clone(),
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .expect("keymap does not compile");
        let mut state = xkb::State::new(&map);
        if shift {
            state.update_key((42u32 + 8).into(), xkb::KeyDirection::Down);
        }
        keys.iter().map(|k| state.key_get_utf8((to_evdev(*k).unwrap() + 8).into())).collect()
    }

    // The physical keys Q W E R T Y and A S D F
    const TOP: [u16; 6] = [0x0C, 0x0D, 0x0E, 0x0F, 0x11, 0x10];
    const HOME: [u16; 4] = [0x00, 0x01, 0x02, 0x03];

    // TIS only works on the main thread, but tests run on other threads; a single test avoids
    // concurrent calls.
    #[test]
    fn remote_keymap_matches_the_mac_layout() {
        let dvorak = apple("com.apple.keylayout.Dvorak");
        assert_eq!(type_keys(&dvorak, &TOP, false), "',.pyf");
        assert_eq!(type_keys(&dvorak, &TOP, true), "\"<>PYF");
        assert_eq!(type_keys(&dvorak, &HOME, false), "aoeu");
        // Dvorak's c is on the QWERTY i key
        assert_eq!(dvorak.key_for('c'), Some(0x22));

        let us = apple("com.apple.keylayout.US");
        assert_eq!(type_keys(&us, &TOP, false), "qwerty");
        assert_eq!(us.key_for('c'), Some(0x08));
    }
}
