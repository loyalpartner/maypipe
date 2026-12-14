//! What we remember about a program's objects.

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};

use wayland_server::backend::protocol::Interface;

pub struct Object {
    pub interface: &'static Interface,
    pub version: u32,
    /// Objects are brought back in the order they were created
    pub order: u64,
    /// Whether the current display has it too, or else whether the last one had
    pub on_display: bool,
    /// It is not brought back on the next display, like menus
    pub gone: bool,
    pub parent: Parent,
    /// The request that created it; empty if the display did
    pub created: Vec<u8>,
    /// The last request of each kind that sets something
    pub settings: BTreeMap<u32, Vec<u8>>,
    pub kind: Kind,
}

/// The object whose request created this one. It may be gone by now, and its number in use by
/// another object.
#[derive(Clone, Copy)]
pub struct Parent {
    pub id: u32,
    pub order: u64,
    pub interface: &'static Interface,
}

pub enum Kind {
    Other,
    Registry,
    Pool(Rc<File>),
    Buffer(Rc<Buffer>),
    /// The requests that shaped it
    Region(Vec<Vec<u8>>),
    Surface(Box<Surface>),
    Callback {
        /// None if the program waits for `wl_display.sync`
        surface: Option<u32>,
    },
    Subsurface {
        surface: u32,
        parent: u32,
    },
    XdgSurface(XdgSurface),
    Toplevel {
        xdg_surface: u32,
        /// The last configuration
        size: (u32, u32),
        states: Vec<u32>,
    },
    Popup {
        xdg_surface: u32,
    },
    /// Scales the content of this surface
    Viewport(u32),
    /// A keyboard, pointer or drag, with the surface it is on
    Focus(Option<u32>),
    TextInput(TextInput),
    /// Something to copy or drag, with the requests that name its formats
    Source {
        offers: Vec<Vec<u8>>,
        /// It is, or was, on the clipboard or being dragged
        used: bool,
    },
}

/// `zwp_text_input_v3`. Text from the input method carries the number of commits the display has
/// seen, and programs ignore it if that is not how many they made.
#[derive(Default)]
pub struct TextInput {
    pub focus: Option<u32>,
    pub commits: u32,
    /// How many of them were before the current display
    pub earlier: u32,
}

/// Shared memory. Holds what the program last sent, so that windows can be shown again.
pub struct File {
    pub id: i32,
    pub content: RefCell<Vec<u8>>,
    /// The display has not been sent the content yet, because nothing shows it
    pub unsent: Cell<bool>,
}

pub struct Buffer {
    pub id: u32,
    pub file: Rc<File>,
    /// offset, width, height, stride, format
    pub layout: [u32; 5],
    /// The display is using it, and the program waits for it to be released
    pub busy: Cell<bool>,
    pub destroyed: Cell<bool>,
}

pub type Region = Rc<Vec<Vec<u8>>>;

#[derive(Default)]
pub struct Surface {
    pub buffer: Option<Rc<Buffer>>,
    pub settings: BTreeMap<u32, Vec<u8>>,
    /// By the name of the request
    pub regions: BTreeMap<&'static str, Option<Region>>,
    /// Waiting for the next frame to be shown
    pub frames: Vec<u32>,
    pub pending: Pending,
    /// Whether it has been committed since it last had no content
    pub committed: bool,
    pub outputs: BTreeSet<u32>,
    /// The surfaces inside and this one itself, from back to front. Empty without any inside.
    pub stack: Vec<u32>,
    pub xdg_surface: Option<u32>,
    /// The size its content is scaled to
    pub scaled_to: Option<(u32, u32)>,
}

/// Takes effect with the next commit.
#[derive(Default)]
pub struct Pending {
    pub buffer: Option<Option<Rc<Buffer>>>,
    pub settings: BTreeMap<u32, Vec<u8>>,
    pub regions: BTreeMap<&'static str, Option<Region>>,
    pub frames: Vec<u32>,
    pub damage: Vec<Vec<u8>>,
}

#[derive(Default)]
pub struct XdgSurface {
    pub surface: u32,
    pub role: Option<u32>,
    pub geometry: Option<(u32, u32)>,
    /// Sent by the current display and not yet acknowledged
    pub serials: Vec<u32>,
    pub configured: bool,
    /// On a new display, waiting to be told its size before its content can be shown
    pub restoring: bool,
}

impl Surface {
    /// Makes everything pending current.
    pub fn commit(&mut self) {
        let pending = std::mem::take(&mut self.pending);
        if let Some(buffer) = pending.buffer {
            self.buffer = buffer;
        }
        self.settings.extend(pending.settings);
        self.regions.extend(pending.regions);
        self.frames.extend(pending.frames);
    }

    /// The size of the content in logical pixels.
    pub fn size(&self) -> Option<(u32, u32)> {
        if self.scaled_to.is_some() {
            return self.scaled_to;
        }
        let [_, width, height, ..] = self.buffer.as_ref()?.layout;
        let scale = self
            .settings
            .values()
            .find_map(|request| {
                let opcode = crate::protocol::opcode(request).ok()?;
                (opcode == SET_BUFFER_SCALE).then(|| crate::wire::word(request, 2).ok())?
            })
            .unwrap_or(1)
            .max(1);
        Some((width / scale, height / scale))
    }
}

/// `xdg_toplevel.state`
pub const MAXIMIZED: u32 = 1;
pub const FULLSCREEN: u32 = 2;

/// `wl_surface.set_buffer_scale`
const SET_BUFFER_SCALE: u32 = 8;

/// Requests of which only the last one of its kind counts, and which take effect without a commit
/// of their own object.
pub fn is_setting(interface: &str, request: &str) -> bool {
    matches!(
        (interface, request),
        ("wl_subsurface", "set_position")
            | ("xdg_surface", "set_window_geometry")
            | ("xdg_toplevel", "set_parent" | "set_title" | "set_app_id" | "set_max_size" | "set_min_size")
            | ("zxdg_toplevel_decoration_v1", "set_mode")
            | ("wp_viewport", "set_source" | "set_destination")
    )
}
