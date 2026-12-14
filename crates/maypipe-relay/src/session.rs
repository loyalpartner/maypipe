//! One program: follows everything it and the display say to each other, and answers in place of the
//! display while there is none.

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    io,
    rc::Rc,
};

use wayland_server::backend::protocol::Interface;

use crate::{
    protocol::{self, build, file_count, opcode, set_word, split, text, Arg, Message, DISPLAY_IDS},
    state::{is_setting, Buffer, File, Kind, Object, Parent, Surface, TextInput, XdgSurface},
    wire::{self, invalid, word, words, Greeting, Input, Output},
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Phase {
    Detached,
    /// Making the new display accept the numbers the program already uses; see `restore.rs`
    Preparing,
    /// The windows have been sent and wait to be configured
    Restoring,
    /// Cleaning up after that
    Settling,
    Live,
}

/// The size of the screen in pixels, as the last display had it. Programs that start without one
/// are told this.
#[derive(Clone, Copy)]
pub struct Screen {
    pub size: (u32, u32),
    pub scale: u32,
}

impl Default for Screen {
    fn default() -> Self {
        Self { size: (3840, 2160), scale: 2 }
    }
}

pub struct Global {
    pub interface: &'static Interface,
    pub version: u32,
    /// The name the program knows it by
    pub name: u32,
    /// Its name on the current display, if it has one
    pub display_name: Option<u32>,
    pub display_version: u32,
}

pub struct Session {
    pub(crate) greeting: Greeting,
    from_program: Input,
    from_display: Input,
    pub to_program: Output,
    pub to_display: Output,
    pub(crate) phase: Phase,
    /// Whether the display understands `MOVE`
    moves: bool,
    pub(crate) objects: BTreeMap<u32, Object>,
    pub(crate) last_order: u64,
    /// Destroyed, but the display has not confirmed yet that their numbers are free
    unconfirmed: BTreeSet<u32>,
    pub(crate) files: HashMap<i32, Rc<File>>,
    /// Files from the program that no Wayland message has claimed yet
    program_queue: VecDeque<i32>,
    display_queue: VecDeque<i32>,
    /// Pipes of the program that it has not seen the end of
    pipes: BTreeSet<i32>,
    /// The display's files and objects under the numbers the program knows them by. Each display
    /// starts counting again.
    display_files: HashMap<i32, i32>,
    last_display_file: i32,
    display_objects: HashMap<u32, u32>,
    pub(crate) globals: Vec<Global>,
    pub(crate) next_temporary: u32,
    /// The current phase ends when this number is free again
    pub(crate) barrier: u32,
    /// While restoring, the pool of each file
    pub(crate) pools: HashMap<i32, u32>,
    /// Requests that clean up after restoring
    pub(crate) cleanup: Vec<Vec<u8>>,
    last_serial: u32,
    screen: Rc<Cell<Screen>>,
}

impl Session {
    /// `screen` is shared by all programs.
    pub fn new(greeting: Greeting, screen: Rc<Cell<Screen>>) -> Self {
        let mut to_program = Output::default();
        to_program.message(wire::VERSION, &[&words(&[greeting.version])]);
        let interface = protocol::display();
        let display = Object {
            interface,
            version: 1,
            order: 0,
            on_display: true,
            gone: false,
            parent: Parent { id: 0, order: 0, interface },
            created: Vec::new(),
            settings: BTreeMap::new(),
            kind: Kind::Other,
        };
        Self {
            greeting,
            from_program: Input::default(),
            from_display: Input::default(),
            to_program,
            to_display: Output::default(),
            phase: Phase::Detached,
            moves: false,
            objects: BTreeMap::from([(1, display)]),
            last_order: 0,
            unconfirmed: BTreeSet::new(),
            files: HashMap::new(),
            program_queue: VecDeque::new(),
            display_queue: VecDeque::new(),
            pipes: BTreeSet::new(),
            display_files: HashMap::new(),
            last_display_file: 0,
            display_objects: HashMap::new(),
            globals: Vec::new(),
            next_temporary: 0,
            barrier: 0,
            pools: HashMap::new(),
            cleanup: Vec::new(),
            last_serial: 0,
            screen,
        }
    }

    /// While windows are being restored the program has to wait.
    pub fn accepts_requests(&self) -> bool {
        matches!(self.phase, Phase::Detached | Phase::Live)
    }

    fn live(&self) -> bool {
        self.phase == Phase::Live
    }

    /// A new display is connected.
    pub fn attach(&mut self) {
        self.moves = false;
        self.to_display.clear();
        self.to_display.bytes.extend_from_slice(&self.greeting.bytes);
        self.prepare();
    }

    // ---- from the program ----

    pub fn program_sent(&mut self, data: &[u8]) -> io::Result<()> {
        self.from_program.extend(data);
        while let Some((kind, body)) = self.from_program.next()? {
            match kind {
                wire::PROTOCOL => {
                    for message in split(&body) {
                        self.request(message?)?;
                    }
                }
                wire::INJECT => {
                    self.program_queue
                        .extend(body.as_chunks::<4>().0.iter().map(|id| word(id, 0).unwrap() as i32));
                }
                wire::OPEN_FILE | wire::EXTEND_FILE | wire::FILL | wire::DIFF | wire::MOVE => {
                    self.file(kind, &body)?;
                }
                wire::OPEN_DMABUF => return Err(invalid("waypipe must be started with --no-gpu")),
                wire::ACK | wire::RESTART | wire::VERSION => {}
                wire::CLOSE => self.to_display.message(kind, &[&body]),
                _ => self.pipe(kind, &body)?,
            }
        }
        Ok(())
    }

    /// Shared memory was created or changed.
    fn file(&mut self, kind: u32, body: &[u8]) -> io::Result<()> {
        let id = word(body, 0)? as i32;
        let live = self.live();
        if kind == wire::OPEN_FILE {
            let content = RefCell::new(vec![0; word(body, 1)? as usize]);
            self.files.insert(id, Rc::new(File { id, content, unsent: Cell::new(false) }));
        } else if let Some(file) = self.files.get(&id) {
            let mut content = file.content.borrow_mut();
            if kind == wire::EXTEND_FILE {
                content.resize(word(body, 1)? as usize, 0);
            } else {
                let compression = self.greeting.compression;
                let (start, end) = wire::change(&mut content, kind, &body[4..], compression)?;
                if live && file.unsent.take() {
                    return self.to_display.fill(id, &content, 0, content.len(), compression);
                }
                if live && kind == wire::MOVE && !self.moves {
                    return self.to_display.fill(id, &content, start, end, compression);
                }
            }
        }
        if live {
            self.to_display.message(kind, &[body]);
        }
        Ok(())
    }

    /// Clipboard content
    fn pipe(&mut self, kind: u32, body: &[u8]) -> io::Result<()> {
        let id = word(body, 0)? as i32;
        match kind {
            wire::OPEN_READ_PIPE | wire::OPEN_WRITE_PIPE | wire::OPEN_PIPE => _ = self.pipes.insert(id),
            wire::PIPE_END => _ = self.pipes.remove(&id),
            _ => {}
        }
        let id = if id < 0 {
            let known = self.display_files.iter().find(|(_, &program)| program == id);
            let Some((&id, _)) = known else { return Ok(()) };
            id
        } else {
            id
        };
        if self.live() {
            self.to_display.message(kind, &[&id.to_le_bytes(), &body[4..]]);
        }
        Ok(())
    }

    /// One Wayland message from the program.
    fn request(&mut self, raw: &[u8]) -> io::Result<()> {
        let id = word(raw, 0)?;
        let object = self.objects.get(&id).ok_or_else(|| invalid("request for an unknown object"))?;
        let (interface, version, order) = (object.interface, object.version, object.order);
        let message = Message::parse(raw, interface.requests)?;
        let used = || message.objects().map(|arg| self.objects.get(&arg.value));
        let missing = message.desc.name == "bind"
            && self.live()
            && self.display_global(message.uint(0), message.uint(2)).is_none();
        let on_display =
            !missing && object.on_display && used().all(|used| used.is_some_and(|used| used.on_display));
        let gone = object.gone || !used().all(|used| used.is_some_and(|used| !used.gone));
        let files: Vec<i32> = (0..file_count(raw)).map_while(|_| self.program_queue.pop_front()).collect();

        if let Some(new) = message.new_object() {
            let (child, version) = match message.desc.child_interface {
                Some(child) => (child, version),
                None => {
                    let global = protocol::global(message.text(1));
                    (global.ok_or_else(|| invalid("unknown global"))?, message.uint(2))
                }
            };
            let kind = self.new_kind(child, id, &message, &files)?;
            self.last_order += 1;
            let parent = Parent { id, order, interface };
            let (created, settings) = (raw.to_vec(), BTreeMap::new());
            let order = self.last_order;
            let object = Object {
                interface: child,
                version,
                order,
                on_display,
                gone,
                parent,
                created,
                settings,
                kind,
            };
            self.objects.insert(new.value, object);
            if self.live() && new.value < DISPLAY_IDS {
                self.use_up_numbers(new.value, on_display);
            }
        }

        let forward = self.live() && on_display;
        let acknowledged = !self.follow(id, interface.name, &message);
        if forward && !acknowledged {
            if let Some(Object { kind: Kind::Buffer(buffer), .. }) = self.objects.get(&message.uint(0)) {
                if message.desc.name == "attach" && buffer.file.unsent.take() {
                    let content = buffer.file.content.borrow();
                    let compression = self.greeting.compression;
                    self.to_display.fill(buffer.file.id, &content, 0, content.len(), compression)?;
                }
            }
            self.forward_request(&message, &files);
        } else if !forward {
            self.drop_pipes(&files);
        }
        if message.desc.is_destructor {
            self.destroy(id);
            if id < DISPLAY_IDS {
                if forward {
                    self.unconfirmed.insert(id);
                } else {
                    self.confirm(id);
                }
            }
        }
        if !forward {
            self.answer(id, interface.name, &message);
        }
        Ok(())
    }

    fn forward_request(&mut self, message: &Message, files: &[i32]) {
        let mut raw = message.raw.to_vec();
        let display_id = |id: u32| {
            let known = self.display_objects.iter().find(|(_, &program)| program == id);
            known.map_or(id, |(&display, _)| display)
        };
        if message.id() >= DISPLAY_IDS {
            set_word(&mut raw, 0, display_id(message.id()));
        }
        for arg in message.objects().filter(|arg| arg.value >= DISPLAY_IDS) {
            set_word(&mut raw, arg.at, display_id(arg.value));
        }
        if message.desc.name == "bind" {
            if let Some((name, version)) = self.display_global(message.uint(0), message.uint(2)) {
                set_word(&mut raw, message.args[0].at, name);
                set_word(&mut raw, message.args[2].at, version);
            }
        }
        self.to_display.wayland(&raw, files);
    }

    /// The display only accepts new numbers in order. So it also has to use those of objects that it
    /// does not see.
    fn use_up_numbers(&mut self, id: u32, on_display: bool) {
        while self.next_temporary < id || (self.next_temporary == id && !on_display) {
            let unused = self.temporary();
            self.ask(1, "sync", &[unused]);
        }
        self.next_temporary = self.next_temporary.max(id + 1);
    }

    /// The display's name for something the program was offered, and the version to use. If the
    /// display has fewer screens than before, the first one takes the place of the others.
    pub(crate) fn display_global(&self, name: u32, version: u32) -> Option<(u32, u32)> {
        let global = self.globals.iter().find(|global| global.name == name)?;
        let mut same = self.globals.iter().filter(|other| other.interface.name == global.interface.name);
        let usable = |global: &Global| {
            let available = global.display_version;
            let enough = available >= version || protocol::same_requests(global.interface, available);
            global.display_name.filter(|_| enough).map(|name| (name, version.min(available)))
        };
        usable(global).or_else(|| same.find_map(usable))
    }

    fn new_kind(
        &mut self,
        child: &'static Interface,
        parent: u32,
        message: &Message,
        files: &[i32],
    ) -> io::Result<Kind> {
        Ok(match child.name {
            "wl_registry" => Kind::Registry,
            "wl_callback" if message.desc.name == "frame" => Kind::Callback { surface: Some(parent) },
            "wl_callback" => Kind::Callback { surface: None },
            "wl_shm_pool" => {
                let file = files.first().and_then(|id| self.files.get(id));
                Kind::Pool(file.ok_or_else(|| invalid("shared memory without a file"))?.clone())
            }
            "wl_buffer" => {
                let Kind::Pool(file) = &self.objects[&parent].kind else {
                    return Err(invalid("a picture outside of shared memory"));
                };
                Kind::Buffer(Rc::new(Buffer {
                    id: message.uint(0),
                    file: file.clone(),
                    layout: [1, 2, 3, 4, 5].map(|index| message.uint(index)),
                    busy: Cell::new(false),
                    destroyed: Cell::new(false),
                }))
            }
            "wl_region" => Kind::Region(Vec::new()),
            "wl_surface" => Kind::Surface(Box::default()),
            "wl_subsurface" => {
                let (surface, parent) = (message.uint(1), message.uint(2));
                if let Some(parent_surface) = self.surface(parent) {
                    if parent_surface.stack.is_empty() {
                        parent_surface.stack.push(parent);
                    }
                    parent_surface.stack.push(surface);
                }
                Kind::Subsurface { surface, parent }
            }
            "xdg_surface" => {
                let surface = message.uint(1);
                if let Some(surface) = self.surface(surface) {
                    surface.xdg_surface = Some(message.uint(0));
                }
                Kind::XdgSurface(XdgSurface { surface, ..XdgSurface::default() })
            }
            "xdg_toplevel" | "xdg_popup" => {
                if let Some(xdg_surface) = self.xdg_surface(parent) {
                    xdg_surface.role = Some(message.uint(0));
                }
                if child.name == "xdg_popup" {
                    Kind::Popup { xdg_surface: parent }
                } else {
                    Kind::Toplevel { xdg_surface: parent, size: (0, 0), states: Vec::new() }
                }
            }
            "wl_keyboard" | "wl_pointer" | "wl_data_device" => Kind::Focus(None),
            "wp_viewport" => Kind::Viewport(message.uint(1)),
            "zwp_text_input_v3" => Kind::TextInput(TextInput::default()),
            "wl_data_source" => Kind::Source { offers: Vec::new(), copied: false },
            _ => Kind::Other,
        })
    }

    /// Remembers what a request changes. Returns false if the display must not see it.
    fn follow(&mut self, id: u32, interface: &str, message: &Message) -> bool {
        let name = message.desc.name;
        let request = message.raw.to_vec();
        let kind = opcode(message.raw).unwrap_or_default();
        let region = match (interface, name) {
            ("wl_surface", "set_opaque_region" | "set_input_region") => {
                self.objects.get(&message.uint(0)).and_then(|object| match &object.kind {
                    Kind::Region(requests) => Some(Rc::new(requests.clone())),
                    _ => None,
                })
            }
            _ => None,
        };
        let buffer = match (interface, name) {
            ("wl_surface", "attach") => {
                self.objects.get(&message.uint(0)).and_then(|object| match &object.kind {
                    Kind::Buffer(buffer) => Some(buffer.clone()),
                    _ => None,
                })
            }
            _ => None,
        };
        let Some(object) = self.objects.get_mut(&id) else { return true };
        if is_setting(interface, name) {
            object.settings.insert(kind, request.clone());
        }
        match (&mut object.kind, name) {
            (Kind::Region(requests), "add" | "subtract") => requests.push(request),
            (Kind::Source { offers, .. }, "offer") => offers.push(request),
            (Kind::Viewport(surface), "set_destination") => {
                let surface = *surface;
                // -1 turns it off
                let size = (message.uint(0), message.uint(1));
                if let Some(surface) = self.surface(surface) {
                    surface.scaled_to = (size.0 as i32 > 0).then_some(size);
                }
            }
            (Kind::TextInput(input), "commit") => input.commits = input.commits.wrapping_add(1),
            (Kind::Focus(_), "set_selection") => {
                let source = self.objects.get_mut(&message.uint(0));
                if let Some(Object { kind: Kind::Source { copied, .. }, .. }) = source {
                    *copied = true;
                }
            }
            (Kind::Surface(surface), _) => {
                let pending = &mut surface.pending;
                match name {
                    "attach" => pending.buffer = Some(buffer),
                    "damage" | "damage_buffer" => pending.damage.push(request),
                    "frame" => pending.frames.push(message.uint(0)),
                    "set_opaque_region" | "set_input_region" => _ = pending.regions.insert(name, region),
                    "set_buffer_transform" | "set_buffer_scale" => {
                        pending.settings.insert(kind, request);
                    }
                    "commit" => {
                        if let Some(Some(buffer)) = &pending.buffer {
                            buffer.busy.set(true);
                        }
                        let unmapped = matches!(pending.buffer, Some(None)) && surface.buffer.is_some();
                        surface.commit();
                        surface.committed = !unmapped;
                    }
                    _ => {}
                }
            }
            (Kind::Subsurface { surface, parent }, "place_above" | "place_below") => {
                let (surface, parent, sibling) = (*surface, *parent, message.uint(0));
                if let Some(parent) = self.surface(parent) {
                    parent.stack.retain(|&other| other != surface);
                    if let Some(at) = parent.stack.iter().position(|&other| other == sibling) {
                        parent.stack.insert(at + usize::from(name == "place_above"), surface);
                    }
                }
            }
            (Kind::Subsurface { .. }, "set_sync" | "set_desync") => {
                object.settings.retain(|_, request| {
                    Message::parse(request, object.interface.requests)
                        .is_ok_and(|message| message.desc.name == "set_position")
                });
                object.settings.insert(kind, request);
            }
            (Kind::XdgSurface(xdg_surface), "set_window_geometry") => {
                xdg_surface.geometry = Some((message.uint(2), message.uint(3)));
            }
            (Kind::XdgSurface(xdg_surface), "ack_configure") => {
                // From an earlier display, or we have already acknowledged it.
                let serial = message.uint(0);
                let Some(at) = xdg_surface.serials.iter().position(|&known| known == serial) else {
                    return false;
                };
                xdg_surface.serials.drain(..=at);
            }
            _ => {}
        }
        true
    }

    /// Does what the display would do after a request that it does not see.
    fn answer(&mut self, id: u32, interface: &str, message: &Message) {
        match (interface, message.desc.name) {
            ("wl_display", "sync") => self.finish_callback(message.uint(0)),
            ("wl_display", "get_registry") => self.announce(message.uint(0)),
            ("wl_registry", "bind") => self.describe(message.uint(3)),
            ("zxdg_output_manager_v1", "get_xdg_output") => {
                self.describe_logical(message.uint(0), message.uint(1));
            }
            ("wl_surface", "commit") => {
                if let Some(buffer) = self.surface(id).and_then(|surface| surface.buffer.clone()) {
                    self.release(&buffer);
                }
                self.configure_new_window(id);
            }
            ("xdg_surface", "get_popup") => {
                self.hide_popup(message.uint(0));
            }
            ("zxdg_decoration_manager_v1", "get_toplevel_decoration") => {
                let mode = if self.live() { CLIENT_SIDE } else { SERVER_SIDE };
                self.send(message.uint(0), "configure", &[mode]);
            }
            ("zxdg_toplevel_decoration_v1", "set_mode") => {
                // A display that does not know about this does not draw title bars.
                let mode = if self.live() { CLIENT_SIDE } else { message.uint(0) };
                self.send(id, "configure", &[mode]);
            }
            ("wl_data_device", "start_drag" | "set_selection") if message.uint(0) != 0 => {
                self.send(message.uint(0), "cancelled", &[]);
            }
            _ => {}
        }
    }

    /// A window without content waits to be told its size.
    fn configure_new_window(&mut self, surface: u32) {
        let Some(surface) = self.surface(surface).filter(|surface| surface.committed) else { return };
        let Some(id) = surface.xdg_surface else { return };
        let Some(xdg_surface) = self.xdg_surface(id).filter(|xdg_surface| !xdg_surface.configured) else {
            return;
        };
        xdg_surface.configured = true;
        let Some(role) = xdg_surface.role else { return };
        let Some(Object { kind: Kind::Toplevel { size, .. }, .. }) = self.objects.get(&role) else { return };
        let (width, height) = *size;
        self.send(role, "configure", &[width, height, 0]);
        self.last_serial += 1;
        self.send(id, "configure", &[self.last_serial]);
    }

    /// Sends an event of our own.
    pub(crate) fn send(&mut self, id: u32, event: &str, args: &[u32]) {
        if let Some(object) = self.objects.get(&id) {
            let event = build(id, object.interface.events, event, args);
            self.to_program.wayland(&event, &[]);
        }
    }

    /// Offers what we know of to a registry of the program.
    fn announce(&mut self, registry: u32) {
        if self.globals.is_empty() {
            let offered = protocol::OFFERED_ALONE.iter().zip(1..);
            self.globals.extend(offered.map(|(&(interface, version), name)| Global {
                interface: protocol::global(interface).unwrap(),
                version,
                name,
                display_name: None,
                display_version: 0,
            }));
        }
        for global in self.globals.iter() {
            self.to_program.wayland(&global_event(registry, global), &[]);
        }
    }

    /// What a display says about itself when a program binds one of its globals.
    fn describe(&mut self, id: u32) {
        let Some(object) = self.objects.get(&id) else { return };
        let version = object.version;
        match object.interface.name {
            "wl_shm" => [ARGB8888, XRGB8888].iter().for_each(|&format| self.send(id, "format", &[format])),
            "wl_seat" => {
                self.send(id, "capabilities", &[POINTER | KEYBOARD]);
                if version >= 2 {
                    self.send(id, "name", &text("seat0"));
                }
            }
            "wl_output" => {
                let Screen { size: (width, height), scale } = self.screen.get();
                let name = [text("maypipe"), text("relay")].concat();
                self.send(id, "geometry", &[&[0; 5][..], &name, &[0]].concat());
                self.send(id, "mode", &[CURRENT | PREFERRED, width, height, 60_000]);
                if version >= 4 {
                    self.send(id, "name", &text("relay"));
                }
                if version >= 2 {
                    self.send(id, "scale", &[scale]);
                    self.send(id, "done", &[]);
                }
            }
            _ => {}
        }
    }

    /// The screen in the units that windows are measured in.
    fn describe_logical(&mut self, id: u32, output: u32) {
        let version = self.objects.get(&id).map_or(0, |object| object.version);
        let Screen { size: (width, height), scale } = self.screen.get();
        self.send(id, "logical_position", &[0, 0]);
        self.send(id, "logical_size", &[width / scale, height / scale]);
        if version >= 2 {
            self.send(id, "name", &text("relay"));
        }
        if version >= 3 {
            self.send(output, "done", &[]);
        } else {
            self.send(id, "done", &[]);
        }
    }

    fn release(&mut self, buffer: &Buffer) {
        if buffer.busy.take() && !buffer.destroyed.get() {
            self.send(buffer.id, "release", &[]);
        }
    }

    /// The number of a destroyed object can be used again.
    fn confirm(&mut self, id: u32) {
        self.send(1, "delete_id", &[id]);
    }

    fn finish_callback(&mut self, id: u32) {
        self.send(id, "done", &[0]);
        self.objects.remove(&id);
        self.confirm(id);
    }

    /// Nobody will use these pipes, which the program must not wait for.
    fn drop_pipes(&mut self, files: &[i32]) {
        for id in files {
            if self.pipes.remove(id) {
                self.to_program.message(wire::PIPE_END, &[&id.to_le_bytes()]);
            }
        }
    }

    fn destroy(&mut self, id: u32) {
        let Some(object) = self.objects.remove(&id) else { return };
        match object.kind {
            Kind::Buffer(buffer) => buffer.destroyed.set(true),
            Kind::Viewport(surface) => {
                if let Some(surface) = self.surface(surface) {
                    surface.scaled_to = None;
                }
                return;
            }
            Kind::Subsurface { surface, parent } => {
                if let Some(parent) = self.surface(parent) {
                    parent.stack.retain(|&other| other != surface);
                }
                if let Some(surface) = self.surface(surface) {
                    surface.buffer = None;
                }
                return;
            }
            Kind::XdgSurface(xdg_surface) => {
                if let Some(surface) = self.surface(xdg_surface.surface) {
                    surface.xdg_surface = None;
                }
                return;
            }
            Kind::Toplevel { xdg_surface, .. } | Kind::Popup { xdg_surface } => {
                let Some(xdg_surface) = self.xdg_surface(xdg_surface) else { return };
                (xdg_surface.role, xdg_surface.configured) = (None, false);
                let surface = xdg_surface.surface;
                if let Some(surface) = self.surface(surface) {
                    (surface.buffer, surface.committed) = (None, false);
                }
                return;
            }
            Kind::Pool(_) | Kind::Surface(_) => {}
            _ => {
                if id >= DISPLAY_IDS {
                    self.display_objects.retain(|_, &mut program| program != id);
                }
                return;
            }
        }
        // Files that neither pools nor pictures need any more. waypipe drops them as well.
        let mut used: BTreeSet<i32> = self.program_queue.iter().copied().collect();
        used.extend(self.objects.values().filter_map(|object| match &object.kind {
            Kind::Pool(file) => Some(file.id),
            Kind::Buffer(buffer) => Some(buffer.file.id),
            _ => None,
        }));
        self.files.retain(|id, file| used.contains(id) || Rc::strong_count(file) > 1);
    }

    pub(crate) fn surface(&mut self, id: u32) -> Option<&mut Surface> {
        match &mut self.objects.get_mut(&id)?.kind {
            Kind::Surface(surface) => Some(surface),
            _ => None,
        }
    }

    pub(crate) fn xdg_surface(&mut self, id: u32) -> Option<&mut XdgSurface> {
        match &mut self.objects.get_mut(&id)?.kind {
            Kind::XdgSurface(xdg_surface) => Some(xdg_surface),
            _ => None,
        }
    }

    // ---- from the display ----

    /// An error means that this display cannot be used any further.
    pub fn display_sent(&mut self, data: &[u8]) -> io::Result<()> {
        self.from_display.extend(data);
        while let Some((kind, body)) = self.from_display.next()? {
            match kind {
                wire::PROTOCOL => {
                    for message in split(&body) {
                        self.event(message?)?;
                    }
                }
                wire::INJECT => {
                    for id in body.as_chunks::<4>().0.iter() {
                        let id = self.display_file(word(id, 0)? as i32);
                        self.display_queue.push_back(id);
                    }
                }
                wire::VERSION => self.moves = word(&body, 0)? == wire::MOVE_VERSION,
                wire::ACK | wire::RESTART => {}
                wire::CLOSE => return Err(io::ErrorKind::ConnectionAborted.into()),
                _ => {
                    let id = word(&body, 0)? as i32;
                    if kind == wire::PIPE_END {
                        self.pipes.remove(&id);
                    }
                    let id = self.display_file(id);
                    self.to_program.message(kind, &[&id.to_le_bytes(), &body[4..]]);
                }
            }
        }
        Ok(())
    }

    /// The number by which the program knows a file. The display's own ones are negative.
    fn display_file(&mut self, id: i32) -> i32 {
        if id >= 0 {
            return id;
        }
        *self.display_files.entry(id).or_insert_with(|| {
            self.last_display_file -= 1;
            self.last_display_file
        })
    }

    /// One Wayland message from the display.
    fn event(&mut self, raw: &[u8]) -> io::Result<()> {
        let display_id = word(raw, 0)?;
        let files: Vec<i32> = (0..file_count(raw)).map_while(|_| self.display_queue.pop_front()).collect();
        if display_id == 1 {
            let message = Message::parse(raw, protocol::display().events)?;
            if message.desc.name == "error" {
                return Err(io::Error::other(format!(
                    "error {} for object {}: {}",
                    message.uint(1),
                    message.uint(0),
                    message.text(2)
                )));
            }
            let id = message.uint(0);
            if self.unconfirmed.remove(&id) {
                self.confirm(id);
            } else if id == self.barrier {
                self.advance()?;
            }
            return Ok(());
        }
        let id = if display_id < DISPLAY_IDS {
            display_id
        } else {
            self.display_objects.get(&display_id).copied().unwrap_or_default()
        };
        // Destroyed already, or only there to restore others
        let Some(object) = self.objects.get(&id).filter(|object| object.on_display) else { return Ok(()) };
        let (interface, version, order) = (object.interface, object.version, object.order);
        let registry = matches!(object.kind, Kind::Registry);
        // Except for one registry, the numbers are only being used up.
        if self.phase == Phase::Preparing && self.registries().next() != Some(id) {
            return Ok(());
        }
        let message = Message::parse(raw, interface.events)?;
        if registry {
            self.offer(id, &message);
            return Ok(());
        }

        let mut raw = raw.to_vec();
        set_word(&mut raw, 0, id);
        for arg in message.objects().filter(|arg| arg.value >= DISPLAY_IDS) {
            let Some(&known) = self.display_objects.get(&arg.value) else { return Ok(()) };
            set_word(&mut raw, arg.at, known);
        }
        if let (Some(new), Some(child)) = (message.new_object(), message.desc.child_interface) {
            let parent = Parent { id, order, interface };
            set_word(&mut raw, new.at, self.add_display_object(new, child, version, parent));
        }
        if !self.observe(id, &message, &mut raw)? {
            return Ok(());
        }
        self.to_program.wayland(&raw, &files);
        if message.desc.is_destructor {
            self.objects.remove(&id);
            if id < DISPLAY_IDS {
                self.unconfirmed.insert(id);
            }
        }
        Ok(())
    }

    /// Gives an object created by the display a number that is free for the program.
    fn add_display_object(
        &mut self,
        new: Arg,
        interface: &'static Interface,
        version: u32,
        parent: Parent,
    ) -> u32 {
        let id = (DISPLAY_IDS..).find(|id| !self.objects.contains_key(id)).unwrap();
        self.last_order += 1;
        let object = Object {
            interface,
            version,
            order: self.last_order,
            on_display: true,
            gone: false,
            parent,
            created: Vec::new(),
            settings: BTreeMap::new(),
            kind: Kind::Other,
        };
        self.objects.insert(id, object);
        self.display_objects.insert(new.value, id);
        id
    }

    /// The display offers something, or no longer does.
    fn offer(&mut self, registry: u32, message: &Message) {
        let display_name = message.uint(0);
        let known = self.globals.iter().position(|global| global.display_name == Some(display_name));
        if message.desc.name == "global_remove" {
            if let Some(at) = known {
                let name = self.globals.remove(at).name;
                let registries: Vec<u32> = self.registries().collect();
                registries.into_iter().for_each(|id| self.send(id, "global_remove", &[name]));
            }
            return;
        }
        let Some(interface) = protocol::global(message.text(1)) else { return };
        let version = message.uint(2).min(interface.version);
        let (at, new) = if let Some(at) = known {
            (at, false)
        } else if let Some(at) = self
            .globals
            .iter()
            .position(|global| global.display_name.is_none() && global.interface.name == interface.name)
            .filter(|_| !self.live())
        {
            // The same as on the previous display
            self.globals[at].display_name = Some(display_name);
            self.globals[at].display_version = version;
            return;
        } else {
            let last = self.globals.iter().map(|global| global.name).max().unwrap_or(0);
            let display_version = version;
            let display_name = Some(display_name);
            let global = Global { interface, version, name: last + 1, display_name, display_version };
            self.globals.push(global);
            (self.globals.len() - 1, true)
        };
        // The program already knows the others, except in a registry it has just created.
        if self.live() {
            let event = global_event(registry, &self.globals[at]);
            self.to_program.wayland(&event, &[]);
        } else if new {
            let registries: Vec<u32> = self.registries().collect();
            for id in registries {
                let event = global_event(id, &self.globals[at]);
                self.to_program.wayland(&event, &[]);
            }
        }
    }

    pub(crate) fn registries(&self) -> impl Iterator<Item = u32> + '_ {
        let registries = self.objects.iter().filter(|(_, object)| matches!(object.kind, Kind::Registry));
        registries.map(|(&id, _)| id)
    }

    /// Remembers what an event changes. Returns false if the program must not see it.
    fn observe(&mut self, id: u32, message: &Message, raw: &mut [u8]) -> io::Result<bool> {
        let name = message.desc.name;
        let Some(object) = self.objects.get_mut(&id) else { return Ok(false) };
        match (&mut object.kind, name) {
            (Kind::Buffer(buffer), "release") => return Ok(buffer.busy.take()),
            (Kind::Callback { surface: Some(surface) }, "done") => {
                let surface = *surface;
                if let Some(surface) = self.surface(surface) {
                    surface.frames.retain(|&frame| frame != id);
                }
            }
            (Kind::Surface(surface), "enter") => _ = surface.outputs.insert(message.uint(0)),
            (Kind::Surface(surface), "leave") => _ = surface.outputs.remove(&message.uint(0)),
            (Kind::Focus(focus), "enter") => {
                // It comes after the serial
                *focus = Some(message.uint(1));
            }
            (Kind::Focus(focus), "leave") => *focus = None,
            (_, "mode") if message.uint(0) & CURRENT != 0 => {
                let size = (message.uint(1), message.uint(2));
                self.screen.set(Screen { size, ..self.screen.get() });
            }
            (_, "scale") => self.screen.set(Screen { scale: message.uint(0).max(1), ..self.screen.get() }),
            (Kind::TextInput(input), "enter") => input.focus = Some(message.uint(0)),
            (Kind::TextInput(input), "leave") => input.focus = None,
            (Kind::TextInput(input), "done") => {
                let commits = message.uint(0).wrapping_add(input.earlier);
                set_word(raw, message.args[0].at, commits);
            }
            (Kind::Toplevel { xdg_surface, size, states }, "configure") => {
                let xdg_surface = *xdg_surface;
                let new_size = (message.uint(0), message.uint(1));
                *states =
                    message.bytes(2).as_chunks::<4>().0.iter().map(|state| word(state, 0).unwrap()).collect();
                if new_size.0 > 0 && new_size.1 > 0 {
                    *size = new_size;
                } else if let Some((width, height)) = self.size_to_keep(xdg_surface) {
                    set_word(raw, message.args[0].at, width);
                    set_word(raw, message.args[1].at, height);
                }
            }
            (Kind::XdgSurface(xdg_surface), "configure") => {
                xdg_surface.configured = true;
                let (serial, surface) = (message.uint(0), xdg_surface.surface);
                if std::mem::take(&mut xdg_surface.restoring) {
                    self.show_again(id, serial, surface)?;
                } else {
                    xdg_surface.serials.push(serial);
                }
            }
            _ => {}
        }
        Ok(true)
    }

    /// A new display leaves the size to the program, which would return to its initial one.
    fn size_to_keep(&mut self, xdg_surface: u32) -> Option<(u32, u32)> {
        let xdg_surface = self.xdg_surface(xdg_surface).filter(|xdg_surface| xdg_surface.restoring)?;
        let (surface, geometry) = (xdg_surface.surface, xdg_surface.geometry);
        geometry.or_else(|| self.surface(surface)?.size())
    }

    // ---- without a display ----

    /// The display is gone. Leaves the program as if nobody were looking at it.
    pub fn detach(&mut self) {
        self.phase = Phase::Detached;
        self.from_display = Input::default();
        self.to_display.clear();
        self.display_queue.clear();
        self.display_files.clear();
        self.display_objects.clear();
        self.cleanup.clear();
        self.globals.iter_mut().for_each(|global| global.display_name = None);

        let ids: Vec<u32> = self.objects.keys().copied().collect();
        let mut popups = Vec::new();
        for id in ids {
            let Some(object) = self.objects.get_mut(&id) else { continue };
            if id >= DISPLAY_IDS {
                (object.on_display, object.gone) = (false, true);
                continue;
            }
            let (order, version, interface) = (object.order, object.version, object.interface.name);
            match &mut object.kind {
                Kind::Focus(focus) => {
                    let focus = focus.take();
                    self.leave(id, interface, version, focus);
                }
                Kind::TextInput(input) => {
                    let focus = input.focus.take();
                    if let Some(surface) = focus.filter(|surface| self.objects.contains_key(surface)) {
                        self.send(id, "leave", &[surface]);
                    }
                }
                // What was copied is already on the other machine, and may be outdated by the time
                // the next display is there.
                Kind::Source { copied: true, .. } if !object.gone => {
                    (object.on_display, object.gone) = (false, true);
                    self.send(id, "cancelled", &[]);
                }
                Kind::Surface(surface) => {
                    let outputs = std::mem::take(&mut surface.outputs);
                    for output in outputs {
                        self.send(id, "leave", &[output]);
                    }
                    self.configure_new_window(id);
                }
                Kind::Buffer(buffer) => {
                    let buffer = buffer.clone();
                    self.release(&buffer);
                }
                Kind::XdgSurface(xdg_surface) => {
                    xdg_surface.serials.clear();
                    xdg_surface.restoring = false;
                }
                Kind::Callback { surface: None } => self.finish_callback(id),
                Kind::Popup { .. } if !object.gone => popups.push((order, id)),
                Kind::Other if interface == "wl_touch" => self.send(id, "cancel", &[]),
                _ => {}
            }
        }
        // Menus have to be closed from the innermost one.
        popups.sort_unstable();
        for (_, id) in popups.into_iter().rev() {
            self.hide_popup(id);
        }
        for id in std::mem::take(&mut self.unconfirmed) {
            self.confirm(id);
        }
        for id in std::mem::take(&mut self.pipes) {
            self.to_program.message(wire::PIPE_END, &[&id.to_le_bytes()]);
        }
        if self.globals.is_empty() {
            // It left before saying what it offers, and the program still waits for that.
            let registries: Vec<u32> = self.registries().collect();
            registries.into_iter().for_each(|registry| self.announce(registry));
        }
    }

    fn leave(&mut self, id: u32, interface: &str, version: u32, focus: Option<u32>) {
        let focus = focus.filter(|surface| self.objects.contains_key(surface));
        if interface == "wl_data_device" {
            if focus.is_some() {
                self.send(id, "leave", &[]);
            }
            self.send(id, "selection", &[0]);
        } else if let Some(surface) = focus {
            self.last_serial += 1;
            self.send(id, "leave", &[self.last_serial, surface]);
            if interface == "wl_pointer" && version >= 5 {
                self.send(id, "frame", &[]);
            }
        }
    }

    /// Closes a menu. It stays closed on the next display.
    fn hide_popup(&mut self, id: u32) {
        let Some(object) = self.objects.get_mut(&id) else { return };
        (object.on_display, object.gone) = (false, true);
        let Kind::Popup { xdg_surface } = object.kind else { return };
        self.send(id, "popup_done", &[]);
        let Some(object) = self.objects.get_mut(&xdg_surface) else { return };
        (object.on_display, object.gone) = (false, true);
        let Kind::XdgSurface(XdgSurface { surface, .. }) = object.kind else { return };
        if let Some(surface) = self.surface(surface) {
            surface.buffer = None;
        }
    }
}

/// `wl_shm.format`
const ARGB8888: u32 = 0;
const XRGB8888: u32 = 1;
/// `wl_seat.capability`
const POINTER: u32 = 1;
const KEYBOARD: u32 = 2;
/// `wl_output.mode`
const CURRENT: u32 = 1;
const PREFERRED: u32 = 2;
/// `zxdg_toplevel_decoration_v1.mode`
pub(crate) const CLIENT_SIDE: u32 = 1;
const SERVER_SIDE: u32 = 2;

/// `wl_registry.global`
fn global_event(registry: u32, global: &Global) -> Vec<u8> {
    let args = [&[global.name][..], &text(global.interface.name), &[global.version]].concat();
    build(registry, protocol::registry().events, "global", &args)
}
