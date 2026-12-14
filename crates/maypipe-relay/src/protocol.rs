//! Wayland messages, read with the descriptions that wayland-rs generates from the protocol files.

use std::{io, sync::OnceLock};

use wayland_protocols::{
    wp::{
        cursor_shape::v1::server::wp_cursor_shape_manager_v1::WpCursorShapeManagerV1,
        text_input::zv3::server::zwp_text_input_manager_v3::ZwpTextInputManagerV3,
        viewporter::server::wp_viewporter::WpViewporter,
    },
    xdg::{
        decoration::zv1::server::zxdg_decoration_manager_v1::ZxdgDecorationManagerV1,
        shell::server::xdg_wm_base::XdgWmBase,
        xdg_output::zv1::server::zxdg_output_manager_v1::ZxdgOutputManagerV1,
    },
};
use wayland_server::{
    backend::protocol::{AllowNull, ArgumentType, Interface, MessageDesc},
    protocol::{
        wl_callback::WlCallback, wl_compositor::WlCompositor, wl_data_device_manager::WlDataDeviceManager,
        wl_output::WlOutput, wl_registry::WlRegistry, wl_seat::WlSeat, wl_shm::WlShm,
        wl_subcompositor::WlSubcompositor,
    },
    Resource,
};

use crate::wire::{invalid, word, words};

/// What we offer while there is no display: everything in `global`, in versions that displays
/// usually have. The page lacks some of the last ones, which programs can do without.
pub const OFFERED_ALONE: [(&str, u32); 12] = [
    ("wl_compositor", 6),
    ("wl_subcompositor", 1),
    ("wl_shm", 1),
    ("wl_data_device_manager", 3),
    ("wl_seat", 9),
    ("wl_output", 4), // xwayland-satellite needs the name, which older ones lack
    ("xdg_wm_base", 5),
    ("zwp_text_input_manager_v3", 1),
    ("zxdg_decoration_manager_v1", 1),
    ("zxdg_output_manager_v1", 3),
    ("wp_cursor_shape_manager_v1", 1),
    ("wp_viewporter", 1),
];

/// Whether windows can be shown without it.
pub fn is_optional(global: &str) -> bool {
    global.starts_with('z') || global.starts_with("wp_")
}

/// Whether a newer version only has more events, so that an older one can stand in for it.
pub fn same_requests(global: &Interface, older: u32) -> bool {
    global.requests.iter().all(|request| request.since <= older && request.child_interface.is_none())
}

/// Objects from here on are numbered by the display, all others by the program.
pub const DISPLAY_IDS: u32 = 0xff00_0000;

/// `wl_display`, which wayland-rs leaves out because it handles it internally.
pub fn display() -> &'static Interface {
    const fn message(
        name: &'static str,
        signature: &'static [ArgumentType],
        child_interface: Option<&'static Interface>,
    ) -> MessageDesc {
        MessageDesc { name, signature, since: 1, is_destructor: false, child_interface, arg_interfaces: &[] }
    }
    static DISPLAY: OnceLock<Interface> = OnceLock::new();
    DISPLAY.get_or_init(|| Interface {
        name: "wl_display",
        version: 1,
        requests: Box::leak(Box::new([
            message("sync", &[ArgumentType::NewId], Some(WlCallback::interface())),
            message("get_registry", &[ArgumentType::NewId], Some(WlRegistry::interface())),
        ])),
        events: Box::leak(Box::new([
            message(
                "error",
                &[ArgumentType::Object(AllowNull::No), ArgumentType::Uint, ArgumentType::Str(AllowNull::No)],
                None,
            ),
            message("delete_id", &[ArgumentType::Uint], None),
        ])),
        c_ptr: None,
    })
}

pub fn registry() -> &'static Interface {
    WlRegistry::interface()
}

/// What programs may use. Everything else is hidden, because we could not bring it back on another
/// display.
pub fn global(name: &str) -> Option<&'static Interface> {
    let known = [
        WlCompositor::interface(),
        WlSubcompositor::interface(),
        WlShm::interface(),
        WlSeat::interface(),
        WlOutput::interface(),
        WlDataDeviceManager::interface(),
        XdgWmBase::interface(),
        ZxdgDecorationManagerV1::interface(),
        ZwpTextInputManagerV3::interface(),
        ZxdgOutputManagerV1::interface(),
        WpCursorShapeManagerV1::interface(),
        WpViewporter::interface(),
    ];
    known.into_iter().find(|interface| interface.name == name)
}

#[derive(Clone, Copy)]
pub struct Arg {
    pub kind: ArgumentType,
    /// Where it is in the message, in words
    pub at: usize,
    /// For text and arrays, the length
    pub value: u32,
}

/// A parsed message. The index of an argument counts file descriptors as well.
pub struct Message<'a> {
    pub raw: &'a [u8],
    pub desc: &'static MessageDesc,
    pub args: Vec<Arg>,
}

impl<'a> Message<'a> {
    pub fn parse(raw: &'a [u8], descs: &'static [MessageDesc]) -> io::Result<Self> {
        let desc = descs.get(opcode(raw)? as usize).ok_or_else(|| invalid("unknown Wayland message"))?;
        let mut at = 2;
        let mut args = Vec::with_capacity(desc.signature.len());
        for &kind in desc.signature {
            if kind == ArgumentType::Fd {
                args.push(Arg { kind, at, value: 0 });
                continue;
            }
            let value = word(raw, at)?;
            args.push(Arg { kind, at, value });
            at += 1;
            if matches!(kind, ArgumentType::Str(_) | ArgumentType::Array) {
                at += (value as usize).div_ceil(4);
            }
        }
        if at * 4 != raw.len() {
            return Err(invalid("wrong length of a Wayland message"));
        }
        Ok(Self { raw, desc, args })
    }

    pub fn id(&self) -> u32 {
        word(self.raw, 0).unwrap_or(0)
    }

    pub fn uint(&self, index: usize) -> u32 {
        self.args.get(index).map_or(0, |arg| arg.value)
    }

    /// The content of text or an array.
    pub fn bytes(&self, index: usize) -> &'a [u8] {
        let Some(arg) = self.args.get(index) else { return &[] };
        let start = (arg.at + 1) * 4;
        self.raw.get(start..start + arg.value as usize).unwrap_or(&[])
    }

    pub fn text(&self, index: usize) -> &'a str {
        std::str::from_utf8(self.bytes(index)).unwrap_or("").trim_end_matches('\0')
    }

    /// The objects it refers to, without the ones it creates.
    pub fn objects(&self) -> impl Iterator<Item = Arg> + '_ {
        self.args.iter().copied().filter(|arg| matches!(arg.kind, ArgumentType::Object(_)) && arg.value != 0)
    }

    pub fn new_object(&self) -> Option<Arg> {
        self.args.iter().copied().find(|arg| arg.kind == ArgumentType::NewId)
    }
}

/// Splits a batch into messages.
pub fn split(mut batch: &[u8]) -> impl Iterator<Item = io::Result<&[u8]>> {
    std::iter::from_fn(move || {
        if batch.is_empty() {
            return None;
        }
        let length = word(batch, 1).map_or(0, |header| header >> 16) as usize;
        if length < 8 || !length.is_multiple_of(4) || length > batch.len() {
            batch = &[];
            return Some(Err(invalid("wrong length of a Wayland message")));
        }
        let (message, rest) = batch.split_at(length);
        batch = rest;
        Some(Ok(message))
    })
}

/// waypipe uses the top 5 bits of the opcode for the number of attached files.
pub fn opcode(message: &[u8]) -> io::Result<u32> {
    Ok(word(message, 1)? & 0x7ff)
}

pub fn file_count(message: &[u8]) -> usize {
    word(message, 1).map_or(0, |header| header >> 11 & 31) as usize
}

pub fn set_word(message: &mut [u8], index: usize, value: u32) {
    message[index * 4..index * 4 + 4].copy_from_slice(&value.to_le_bytes());
}

/// Builds a message whose arguments are all numbers. File descriptors are left out of `args`.
pub fn build(id: u32, descs: &[MessageDesc], name: &str, args: &[u32]) -> Vec<u8> {
    let opcode = descs.iter().position(|desc| desc.name == name).expect("a message of this interface");
    let files = descs[opcode].signature.iter().filter(|&&kind| kind == ArgumentType::Fd).count();
    let length = 8 + args.len() * 4;
    let header = (length << 16 | files << 11 | opcode) as u32;
    [words(&[id, header]), words(args)].concat()
}

/// Text as an argument for `build`
pub fn text(text: &str) -> Vec<u32> {
    let mut bytes = [text.as_bytes(), b"\0"].concat();
    let length = bytes.len() as u32;
    bytes.resize(bytes.len().next_multiple_of(4), 0);
    let words = bytes.as_chunks::<4>().0.iter().map(|word| u32::from_le_bytes(*word));
    std::iter::once(length).chain(words).collect()
}

/// `wl_registry.bind`
pub fn bind(from: u32, name: u32, interface: &str, version: u32, id: u32) -> Vec<u8> {
    let args = [&[name][..], &text(interface), &[version, id]].concat();
    build(from, registry().requests, "bind", &args)
}
