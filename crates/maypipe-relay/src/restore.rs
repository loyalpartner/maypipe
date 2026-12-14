//! Shows the windows again on a new display.
//!
//! The program goes on using the numbers of its objects, so the new display has to know them by the
//! same ones. A display only accepts a new number if all lower ones have been used before. So first
//! we use up all numbers for requests that are over at once, and then create the objects in their
//! original order.

use std::{collections::HashMap, io, rc::Rc};

use wayland_server::backend::protocol::MessageDesc;

use crate::{
    alone::CLIENT_SIDE,
    protocol::{self, bind, build, set_word, Message, DISPLAY_IDS},
    session::{Global, Phase, Session},
    state::{Buffer, File, Kind, Region, FULLSCREEN, MAXIMIZED},
    wire::{self, invalid, words},
};

impl Session {
    /// Uses up the numbers and asks what the display offers.
    pub(crate) fn prepare(&mut self) {
        let Some(registry) = self.registries().next() else {
            self.phase = Phase::Live;
            self.next_temporary = 2;
            return;
        };
        self.phase = Phase::Preparing;
        self.pools.clear();
        let last = self.objects.range(..DISPLAY_IDS).next_back().map_or(1, |(&id, _)| id);
        for id in 2..=last + 1 {
            self.ask(1, if id == registry { "get_registry" } else { "sync" }, &[id]);
        }
        self.barrier = last + 1;
        self.next_temporary = last + 1;
    }

    /// The display has finished a phase.
    pub(crate) fn advance(&mut self) -> io::Result<()> {
        self.barrier = 0;
        match self.phase {
            Phase::Preparing => {
                self.phase = Phase::Restoring;
                self.restore()?;
                eprintln!("showing windows again: {} KB", self.to_display.bytes.len() / 1024);
                self.wait();
            }
            Phase::Restoring => self.settle(),
            Phase::Settling => self.phase = Phase::Live,
            Phase::Detached | Phase::Live => {}
        }
        Ok(())
    }

    /// Cleans up once all windows are there.
    fn settle(&mut self) {
        let waiting = |kind: &Kind| matches!(kind, Kind::XdgSurface(xdg_surface) if xdg_surface.restoring);
        if self.barrier != 0 || self.objects.values().any(|object| waiting(&object.kind)) {
            return;
        }
        for request in std::mem::take(&mut self.cleanup) {
            self.to_display.wayland(&request, &[]);
        }
        self.phase = Phase::Settling;
        self.wait();
    }

    fn wait(&mut self) {
        self.barrier = self.temporary();
        self.ask(1, "sync", &[self.barrier]);
    }

    pub(crate) fn temporary(&mut self) -> u32 {
        self.next_temporary += 1;
        self.next_temporary - 1
    }

    /// Sends a request with only numbers as arguments to one of the program's objects.
    pub(crate) fn ask(&mut self, id: u32, request: &str, args: &[u32]) {
        if let Some(object) = self.objects.get(&id) {
            let request = build(id, object.interface.requests, request, args);
            self.to_display.wayland(&request, &[]);
        }
    }

    fn restore(&mut self) -> io::Result<()> {
        let first_registry = self.registries().next();
        self.objects.values_mut().for_each(|object| object.on_display = !object.gone);
        let mut order: Vec<(u64, u32)> = self
            .objects
            .range(2..DISPLAY_IDS)
            .filter(|(_, object)| object.on_display)
            .map(|(&id, object)| (object.order, id))
            .collect();
        order.sort_unstable();

        // Only what can be seen is sent now, the rest when the program uses it. It may as well drop
        // it, and waypipe does not expect that while it is still unpacking the content.
        let mut files: HashMap<i32, Rc<File>> = self.files.clone();
        files.values().for_each(|file| file.unsent.set(true));
        for object in self.objects.values() {
            if let Kind::Surface(surface) = &object.kind {
                let pending = surface.pending.buffer.iter().flatten();
                for buffer in surface.buffer.iter().chain(pending) {
                    buffer.file.unsent.set(false);
                    files.insert(buffer.file.id, buffer.file.clone());
                }
            }
        }
        for file in files.values() {
            let content = file.content.borrow();
            let size = content.len();
            self.to_display.message(wire::OPEN_FILE, &[&words(&[file.id as u32, size as u32])]);
            if !file.unsent.get() {
                self.to_display.fill(file.id, &content, 0, size, self.greeting.compression)?;
            }
        }

        for object in self.objects.values_mut() {
            if let Kind::TextInput(input) = &mut object.kind {
                input.earlier = input.commits;
            }
        }
        let mut substitutes = HashMap::new();
        for &(_, id) in &order {
            if Some(id) != first_registry {
                self.create(id, &mut substitutes)?;
            }
        }
        order.retain(|(_, id)| self.objects[id].on_display);
        for &(_, id) in &order {
            self.set_up(id);
        }
        // Surfaces inside of others first: they only appear together with the outer one.
        for &(_, id) in order.iter().rev() {
            self.show(id)?;
        }
        Ok(())
    }

    /// Creates an object as the program did. `substitutes` are globals that the program has
    /// released but still uses objects of.
    fn create(&mut self, id: u32, substitutes: &mut HashMap<&'static str, u32>) -> io::Result<()> {
        let object = &self.objects[&id];
        let (parent, version) = (object.parent, object.version);
        match &object.kind {
            Kind::Callback { .. } => return Ok(()), // belongs to a commit
            Kind::Buffer(buffer) => {
                let buffer = buffer.clone();
                return self.create_buffer(&buffer, Some(id)).map(|_| ());
            }
            _ => {}
        }
        let mut request = object.created.clone();
        let message = Message::parse(&object.created, parent.interface.requests)?;
        // It may belong to a surface that is gone, whose number may be in use by a newer object. Or
        // it belongs to something that only other displays have.
        let order = object.order;
        let older =
            |id: &u32| self.objects.get(id).is_some_and(|other| other.on_display && other.order < order);
        let creator = self.objects.get(&parent.id).filter(|creator| creator.order == parent.order);
        let orphan = creator.is_none();
        let missing = if message.desc.name == "bind" {
            protocol::is_optional(message.text(1)) && self.display_global(message.uint(0), version).is_none()
        } else if orphan {
            let name = parent.interface.name;
            let offered = |global: &Global| global.interface.name == name && global.display_name.is_some();
            protocol::is_optional(name) && !self.globals.iter().any(offered)
        } else {
            false
        };
        if missing
            || creator.is_some_and(|creator| !creator.on_display)
            || !message.objects().all(|arg| older(&arg.value))
        {
            let decoration = object.interface.name == "zxdg_toplevel_decoration_v1";
            self.objects.get_mut(&id).unwrap().on_display = false;
            if decoration {
                // This display does not draw title bars.
                self.send(id, "configure", &[CLIENT_SIDE]);
            }
            return Ok(());
        }
        let mut attached = Vec::new();
        match &object.kind {
            Kind::Pool(file) => {
                // It may have grown since.
                set_word(&mut request, message.args[2].at, file.content.borrow().len() as u32);
                attached.push(file.id);
                self.pools.insert(file.id, id);
            }
            _ if message.desc.name == "bind" => {
                let offered = self.display_global(message.uint(0), version);
                let (name, version) = offered.ok_or_else(|| {
                    io::Error::other(format!("it does not offer {} {version}", message.text(1)))
                })?;
                set_word(&mut request, message.args[0].at, name);
                set_word(&mut request, message.args[2].at, version);
            }
            _ => {}
        }
        if orphan {
            let name = parent.interface.name;
            let substitute = match substitutes.get(name) {
                Some(&substitute) => substitute,
                None => {
                    let substitute = self.bind_again(name, version)?;
                    substitutes.insert(name, substitute);
                    substitute
                }
            };
            set_word(&mut request, 0, substitute);
        }
        self.to_display.wayland(&request, &attached);
        Ok(())
    }

    /// Binds a global for our own use.
    fn bind_again(&mut self, interface: &str, version: u32) -> io::Result<u32> {
        let global = self.globals.iter().find(|global| global.interface.name == interface);
        let name = global.and_then(|global| global.display_name);
        let (Some(name), Some(registry)) = (name, self.registries().next()) else {
            return Err(invalid("an object whose creator is gone"));
        };
        let id = self.temporary();
        self.to_display.wayland(&bind(registry, name, interface, version, id), &[]);
        let requests = protocol::global(interface).map_or(&[][..], |interface| interface.requests);
        let destroy = |request: &&MessageDesc| request.is_destructor && request.since <= version;
        if let Some(request) = requests.iter().find(destroy) {
            // The program is going to use this number itself.
            self.cleanup.push(build(id, requests, request.name, &[]));
        }
        Ok(id)
    }

    /// Without an `id` it gets a temporary one, which is returned.
    fn create_buffer(&mut self, buffer: &Buffer, id: Option<u32>) -> io::Result<u32> {
        let pool = self.pool(&buffer.file)?;
        // New numbers have to be used in order.
        let id = id.unwrap_or_else(|| self.temporary());
        let [offset, width, height, stride, format] = buffer.layout;
        let args = [id, offset, width, height, stride, format];
        self.to_display.wayland(&build(pool, pool_requests(), "create_buffer", &args), &[]);
        Ok(id)
    }

    /// The pool of a file. Programs usually destroy theirs early, and then we need one of our own.
    /// waypipe only lets us use a file for one pool.
    fn pool(&mut self, file: &File) -> io::Result<u32> {
        if let Some(&pool) = self.pools.get(&file.id) {
            return Ok(pool);
        }
        let shm = self
            .objects
            .iter()
            .find(|(_, object)| object.interface.name == "wl_shm" && object.on_display)
            .map(|(&id, _)| id);
        let shm = match shm {
            Some(shm) => shm,
            None => self.bind_again("wl_shm", 1)?,
        };
        let pool = self.temporary();
        let size = file.content.borrow().len() as u32;
        let requests = protocol::global("wl_shm").unwrap().requests;
        self.to_display.wayland(&build(shm, requests, "create_pool", &[pool, size]), &[file.id]);
        self.cleanup.push(build(pool, pool_requests(), "destroy", &[]));
        self.pools.insert(file.id, pool);
        Ok(pool)
    }

    /// Everything that does not belong to the content of a surface.
    fn set_up(&mut self, id: u32) {
        let object = &self.objects[&id];
        let mut requests: Vec<Vec<u8>> = object.settings.values().cloned().collect();
        match &object.kind {
            Kind::Region(shape) => requests.extend(shape.iter().cloned()),
            Kind::Source { offers, .. } => requests.extend(offers.iter().cloned()),
            Kind::Surface(surface) if !surface.stack.is_empty() => {
                let stack = surface.stack.clone();
                let own = stack.iter().position(|&surface| surface == id).unwrap_or(0);
                let (below, above) = (&stack[..own], &stack[own + 1..]);
                let mut next_to = id;
                for &surface in above {
                    self.place(surface, "place_above", next_to);
                    next_to = surface;
                }
                next_to = id;
                for &surface in below.iter().rev() {
                    self.place(surface, "place_below", next_to);
                    next_to = surface;
                }
                return;
            }
            Kind::Toplevel { states, .. } => {
                let interface = object.interface.requests;
                // macOS says that windows of a fixed size are maximized.
                let limit = |name| {
                    let opcode = interface.iter().position(|request| request.name == name)? as u32;
                    object.settings.get(&opcode)?.get(8..)
                };
                let smallest = limit("set_min_size");
                let fixed = smallest.is_some_and(|size| size != [0; 8]) && smallest == limit("set_max_size");
                if states.contains(&MAXIMIZED) && !fixed {
                    requests.push(build(id, interface, "set_maximized", &[]));
                }
                if states.contains(&FULLSCREEN) {
                    requests.push(build(id, interface, "set_fullscreen", &[0]));
                }
            }
            _ => {}
        }
        let descs = self.objects[&id].interface.requests;
        for request in requests {
            let valid = Message::parse(&request, descs).is_ok_and(|message| {
                let mut objects = message.objects();
                objects.all(|arg| self.objects.get(&arg.value).is_some_and(|object| object.on_display))
            });
            if valid {
                self.to_display.wayland(&request, &[]);
            }
        }
    }

    fn place(&mut self, surface: u32, request: &str, next_to: u32) {
        let subsurface = self.objects.iter().find(|(_, object)| {
            object.on_display
                && matches!(object.kind, Kind::Subsurface { surface: own, .. } if own == surface)
        });
        if let Some((&id, _)) = subsurface {
            self.ask(id, request, &[next_to]);
        }
    }

    /// Shows a surface, or asks for the size of a window first.
    fn show(&mut self, id: u32) -> io::Result<()> {
        let Some(surface) = self.surface(id) else { return Ok(()) };
        let (committed, visible) = (surface.committed, surface.buffer.is_some());
        if let Some(xdg_surface) = surface.xdg_surface {
            let Some(object) = self.xdg_surface(xdg_surface) else { return Ok(()) };
            object.serials.clear();
            // A menu that we have closed is not told its size.
            let role = object.role;
            let there = role.is_some_and(|role| self.objects.get(&role).is_some_and(|role| role.on_display));
            let restoring = committed && visible && there;
            self.xdg_surface(xdg_surface).unwrap().restoring = restoring;
            if restoring {
                self.ask(id, "commit", &[]);
                return Ok(());
            }
        }
        if committed {
            self.commit_again(id)?;
        }
        self.send_pending(id)
    }

    /// The new display has told the size of a window, which can be shown now.
    pub(crate) fn show_again(&mut self, xdg_surface: u32, serial: u32, surface: u32) -> io::Result<()> {
        self.ask(xdg_surface, "ack_configure", &[serial]);
        self.commit_again(surface)?;
        self.send_pending(surface)?;
        if self.phase == Phase::Restoring {
            self.settle();
        }
        Ok(())
    }

    /// Commits the content that was last shown.
    fn commit_again(&mut self, id: u32) -> io::Result<()> {
        let version = self.objects[&id].version;
        let Some(surface) = self.surface(id) else { return Ok(()) };
        let (buffer, frames) = (surface.buffer.clone(), surface.frames.clone());
        let settings: Vec<_> = surface.settings.values().cloned().collect();
        let regions: Vec<_> = surface.regions.iter().map(|(&name, region)| (name, region.clone())).collect();
        settings.iter().for_each(|request| self.to_display.wayland(request, &[]));
        for (name, region) in regions {
            self.set_region(id, name, region)?;
        }
        if let Some(buffer) = buffer {
            self.attach_buffer(id, &buffer)?;
            let damage = if version >= 4 { "damage_buffer" } else { "damage" };
            self.ask(id, damage, &[0, 0, i32::MAX as u32, i32::MAX as u32]);
        }
        frames.into_iter().for_each(|frame| self.ask(id, "frame", &[frame]));
        self.ask(id, "commit", &[]);
        Ok(())
    }

    /// What the program has set for its next commit.
    fn send_pending(&mut self, id: u32) -> io::Result<()> {
        let Some(surface) = self.surface(id) else { return Ok(()) };
        let pending = &surface.pending;
        let (buffer, frames) = (pending.buffer.clone(), pending.frames.clone());
        let requests: Vec<_> = pending.settings.values().chain(&pending.damage).cloned().collect();
        let regions: Vec<_> = pending.regions.iter().map(|(&name, region)| (name, region.clone())).collect();
        match buffer {
            Some(Some(buffer)) => self.attach_buffer(id, &buffer)?,
            Some(None) => self.ask(id, "attach", &[0, 0, 0]),
            None => {}
        }
        requests.iter().for_each(|request| self.to_display.wayland(request, &[]));
        for (name, region) in regions {
            self.set_region(id, name, region)?;
        }
        frames.into_iter().for_each(|frame| self.ask(id, "frame", &[frame]));
        Ok(())
    }

    fn attach_buffer(&mut self, surface: u32, buffer: &Buffer) -> io::Result<()> {
        let id = if buffer.destroyed.get() {
            let id = self.create_buffer(buffer, None)?;
            let requests = pool_requests()[0].child_interface.unwrap().requests;
            self.cleanup.push(build(id, requests, "destroy", &[]));
            id
        } else {
            buffer.id
        };
        self.ask(surface, "attach", &[id, 0, 0]);
        Ok(())
    }

    /// The region the program used may be gone or have another shape by now.
    fn set_region(&mut self, surface: u32, request: &str, region: Option<Region>) -> io::Result<()> {
        let Some(shape) = region else {
            self.ask(surface, request, &[0]);
            return Ok(());
        };
        let compositor = protocol::global("wl_compositor").unwrap().requests;
        let known = self.objects.iter().find(|(_, object)| object.interface.name == "wl_compositor");
        let parent = match known.map(|(&id, _)| id) {
            Some(id) => id,
            None => self.bind_again("wl_compositor", 1)?,
        };
        let id = self.temporary();
        self.to_display.wayland(&build(parent, compositor, "create_region", &[id]), &[]);
        for step in shape.iter() {
            let mut step = step.clone();
            set_word(&mut step, 0, id);
            self.to_display.wayland(&step, &[]);
        }
        self.ask(surface, request, &[id]);
        let requests = compositor[1].child_interface.unwrap().requests;
        self.to_display.wayland(&build(id, requests, "destroy", &[]), &[]);
        Ok(())
    }
}

fn pool_requests() -> &'static [MessageDesc] {
    protocol::global("wl_shm").unwrap().requests[0].child_interface.unwrap().requests
}
