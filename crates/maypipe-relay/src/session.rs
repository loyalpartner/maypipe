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
    alone::CURRENT,
    protocol::{self, build, file_count, set_word, split, text, Arg, Message, DISPLAY_IDS},
    state::{Buffer, File, Kind, Object, Parent, Surface, XdgSurface},
    wire::{self, invalid, word, words, Greeting, Input, Output},
};

/// The error with which maypipe ends a program that does not close by itself
const QUIT: &str = "quit by the user";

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
    pub(crate) from_display: Input,
    pub to_program: Output,
    pub to_display: Output,
    pub(crate) phase: Phase,
    /// Whether the display understands `MOVE`
    moves: bool,
    pub(crate) objects: BTreeMap<u32, Object>,
    pub(crate) last_order: u64,
    /// Numbers that were only used up. The program may use them already while the display still answers.
    pub(crate) placeholders: BTreeSet<u32>,
    /// Objects that the display has to describe, and the program waits for that
    pub(crate) undescribed: BTreeSet<u32>,
    /// Destroyed, but the display has not confirmed yet that their numbers are free
    pub(crate) unconfirmed: BTreeSet<u32>,
    pub(crate) files: HashMap<i32, Rc<File>>,
    /// Files from the program that no Wayland message has claimed yet
    pub(crate) program_queue: VecDeque<i32>,
    pub(crate) display_queue: VecDeque<i32>,
    /// Pipes of the program that it has not seen the end of
    pub(crate) pipes: BTreeSet<i32>,
    /// The display's files and objects under the numbers the program knows them by. Each display
    /// starts counting again.
    pub(crate) display_files: HashMap<i32, i32>,
    last_display_file: i32,
    pub(crate) display_objects: HashMap<u32, u32>,
    pub(crate) globals: Vec<Global>,
    pub(crate) next_temporary: u32,
    /// The current phase ends when this number is free again
    pub(crate) barrier: u32,
    /// While restoring, the pool of each file
    pub(crate) pools: HashMap<i32, u32>,
    /// Requests that clean up after restoring
    pub(crate) cleanup: Vec<Vec<u8>>,
    pub(crate) last_serial: u32,
    pub(crate) screen: Rc<Cell<Screen>>,
    /// The user has ended the program on the display
    pub quit: bool,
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
            placeholders: BTreeSet::new(),
            undescribed: BTreeSet::new(),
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
            quit: false,
        }
    }

    /// While windows are being restored the program has to wait.
    pub fn accepts_requests(&self) -> bool {
        matches!(self.phase, Phase::Detached | Phase::Live)
    }

    pub(crate) fn live(&self) -> bool {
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
            if let ("get_registry" | "bind" | "get_xdg_output", Some(new)) =
                (message.desc.name, message.new_object())
            {
                self.undescribed.insert(new.value);
            }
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
            self.placeholders.insert(unused);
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

    /// Sends an event of our own.
    pub(crate) fn send(&mut self, id: u32, event: &str, args: &[u32]) {
        if let Some(object) = self.objects.get(&id) {
            let event = build(id, object.interface.events, event, args);
            self.to_program.wayland(&event, &[]);
        }
    }

    pub(crate) fn release(&mut self, buffer: &Buffer) {
        if buffer.busy.take() && !buffer.destroyed.get() {
            self.send(buffer.id, "release", &[]);
        }
    }

    /// The number of a destroyed object can be used again.
    pub(crate) fn confirm(&mut self, id: u32) {
        self.send(1, "delete_id", &[id]);
    }

    pub(crate) fn finish_callback(&mut self, id: u32) {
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
                self.quit = message.text(2) == QUIT;
                return Err(io::Error::other(format!(
                    "error {} for object {}: {}",
                    message.uint(1),
                    message.uint(0),
                    message.text(2)
                )));
            }
            let id = message.uint(0);
            if self.placeholders.remove(&id) {
                return Ok(());
            }
            if self.unconfirmed.remove(&id) {
                self.confirm(id);
            } else if id == self.barrier {
                self.advance()?;
            }
            return Ok(());
        }
        if self.placeholders.contains(&display_id) {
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
        self.undescribed.remove(&id);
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
            (_, "done") if object.interface.name == "wl_output" => {
                // A display without xdg-output leaves the earlier logical size, which programs such
                // as Qt ones keep their windows within.
                let stale = self.objects.iter().filter(|(_, logical)| {
                    let of_this = word(&logical.created, 3).ok() == Some(id);
                    logical.interface.name == "zxdg_output_v1" && !logical.on_display && of_this
                });
                for logical in stale.map(|(&logical, _)| logical).collect::<Vec<_>>() {
                    self.describe_logical(logical, id);
                }
            }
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
}

/// `wl_registry.global`
pub(crate) fn global_event(registry: u32, global: &Global) -> Vec<u8> {
    let args = [&[global.name][..], &text(global.interface.name), &[global.version]].concat();
    build(registry, protocol::registry().events, "global", &args)
}
