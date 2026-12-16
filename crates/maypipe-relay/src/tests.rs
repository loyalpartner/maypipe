//! A program and displays that check every number they are given, as real ones do.

use std::{
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};

use wayland_server::backend::protocol::{Interface, MessageDesc};

use crate::{
    protocol::{self, bind, build, split, Message},
    session::Session,
    wire::{self, word, words, Compression, Greeting, Input, Output, GREETING},
};

const LZ4: u32 = 1 << 16 | 0xf << 3 | 2 << 8;

const WIDTH: u32 = 4;
const HEIGHT: u32 = 2;
const SIZE: u32 = WIDTH * HEIGHT * 4;

// The program's objects
const REGISTRY: u32 = 2;
const COMPOSITOR: u32 = 3;
const SHM: u32 = 4;
const WM_BASE: u32 = 5;
const SURFACE: u32 = 6;
const XDG_SURFACE: u32 = 7;
const TOPLEVEL: u32 = 8;
const POOL: u32 = 9;
const BUFFER: u32 = 10;
const FRAME: u32 = 11;

const FILE: i32 = 1;

/// Named from `Display::first_name` on
const OFFERED: [&str; 8] = [
    "wl_compositor",
    "wl_shm",
    "xdg_wm_base",
    "wl_seat",
    "wl_data_device_manager",
    "zwp_text_input_manager_v3",
    "wp_viewporter",
    "wl_output",
];

struct Display {
    input: Input,
    greeted: bool,
    objects: BTreeMap<u32, &'static Interface>,
    /// All numbers below this one have been used
    next: u32,
    files: BTreeMap<i32, Vec<u8>>,
    claimed: BTreeSet<i32>,
    queue: Vec<i32>,
    pools: BTreeMap<u32, i32>,
    buffers: BTreeMap<u32, i32>,
    attached: Option<u32>,
    /// The content of the window after each commit
    shown: Vec<Option<Vec<u8>>>,
    title: String,
    maximized: bool,
    frames: Vec<u32>,
    last_serial: u32,
    acknowledged: Vec<u32>,
    /// Names of globals start here, so that they differ between displays
    first_name: u32,
}

impl Display {
    fn new(first_name: u32) -> Self {
        Self {
            input: Input::default(),
            greeted: false,
            objects: BTreeMap::from([(1, protocol::display())]),
            next: 2,
            files: BTreeMap::new(),
            claimed: BTreeSet::new(),
            queue: Vec::new(),
            pools: BTreeMap::new(),
            buffers: BTreeMap::new(),
            attached: None,
            shown: Vec::new(),
            title: String::new(),
            maximized: false,
            frames: Vec::new(),
            last_serial: first_name * 100,
            acknowledged: Vec::new(),
            first_name,
        }
    }

    fn send(&self, output: &mut Output, id: u32, event: &str, args: &[u32]) {
        output.wayland(&build(id, self.objects[&id].events, event, args), &[]);
    }

    /// Handles everything the relay has sent, and returns the answer.
    fn receive(&mut self, data: &[u8]) -> Vec<u8> {
        let data = if self.greeted { data } else { &data[GREETING..] };
        self.greeted = true;
        self.input.extend(data);
        let mut output = Output::default();
        while let Some((kind, body)) = self.input.next().unwrap() {
            let id = word(&body, 0).unwrap() as i32;
            match kind {
                wire::INJECT => {
                    assert!(self.claimed.insert(id), "waypipe lets each file be claimed only once");
                    self.queue.push(id);
                }
                wire::OPEN_FILE => {
                    assert!(self.files.insert(id, vec![0; word(&body, 1).unwrap() as usize]).is_none());
                }
                wire::FILL => {
                    let file = self.files.get_mut(&id).unwrap();
                    wire::change(file, kind, &body[4..], Compression::Lz4).unwrap();
                }
                wire::PROTOCOL => {
                    for message in split(&body) {
                        self.request(message.unwrap(), &mut output);
                    }
                }
                _ => panic!("unexpected message {kind}"),
            }
        }
        output.bytes.to_vec()
    }

    fn request(&mut self, raw: &[u8], output: &mut Output) {
        let id = word(raw, 0).unwrap();
        let interface = *self.objects.get(&id).unwrap_or_else(|| panic!("unknown object {id}"));
        let message = Message::parse(raw, interface.requests).unwrap();
        for arg in message.objects() {
            assert!(
                self.objects.contains_key(&arg.value),
                "{} refers to a missing object",
                message.desc.name
            );
        }
        if let Some(new) = message.new_object() {
            let child = message.desc.child_interface.or_else(|| protocol::global(message.text(1)));
            assert!(new.value <= self.next, "{} skips numbers", message.desc.name);
            assert!(self.objects.insert(new.value, child.unwrap()).is_none(), "{} is in use", new.value);
            self.next = self.next.max(new.value + 1);
        }
        let first = message.uint(0);
        match (interface.name, message.desc.name) {
            ("wl_display", "sync") => {
                self.send(output, first, "done", &[0]);
                self.delete(first, output);
            }
            ("wl_display", "get_registry") => {
                for (index, name) in OFFERED.iter().chain(&["unknown"]).enumerate() {
                    let mut text = [name.as_bytes(), b"\0"].concat();
                    let length = text.len() as u32;
                    text.resize(text.len().next_multiple_of(4), 0);
                    let head =
                        words(&[first, (20 + text.len() as u32) << 16, self.first_name + index as u32]);
                    output.wayland(&[head, words(&[length]), text, words(&[6])].concat(), &[]);
                }
            }
            ("wl_registry", "bind") => {
                assert_eq!(OFFERED[(first - self.first_name) as usize], message.text(1));
                if message.text(1) == "wl_shm" {
                    self.send(output, message.uint(3), "format", &[0]);
                }
            }
            ("wl_shm", "create_pool") => _ = self.pools.insert(first, self.queue.remove(0)),
            ("wl_shm_pool", "create_buffer") => _ = self.buffers.insert(first, self.pools[&id]),
            ("xdg_toplevel", "set_maximized") => self.maximized = true,
            ("xdg_toplevel", "set_title") => self.title = message.text(0).into(),
            ("xdg_surface", "ack_configure") => self.acknowledged.push(first),
            ("wl_surface", "attach") => self.attached = Some(first),
            ("wl_surface", "frame") => self.frames.push(first),
            ("wl_surface", "commit") => {
                if let Some(buffer) = self.attached.take() {
                    self.shown.push(Some(self.files[&self.buffers[&buffer]].clone()));
                } else {
                    self.shown.push(None);
                    self.configure(output);
                }
            }
            _ => {}
        }
        if message.desc.is_destructor {
            self.delete(id, output);
        }
    }

    fn delete(&mut self, id: u32, output: &mut Output) {
        self.objects.remove(&id);
        if id < protocol::DISPLAY_IDS {
            self.send(output, 1, "delete_id", &[id]);
        }
    }

    fn configure(&mut self, output: &mut Output) {
        self.last_serial += 1;
        self.send(output, TOPLEVEL, "configure", &[0, 0, 0]);
        self.send(output, XDG_SURFACE, "configure", &[self.last_serial]);
    }

    fn finish_frame(&mut self) -> Vec<u8> {
        let mut output = Output::default();
        for frame in std::mem::take(&mut self.frames) {
            self.send(&mut output, frame, "done", &[0]);
            self.delete(frame, &mut output);
        }
        output.bytes.to_vec()
    }
}

/// Passes messages back and forth until both are quiet.
fn settle(session: &mut Session, display: &mut Display) {
    while !session.to_display.bytes.is_empty() {
        let data = session.to_display.bytes.to_vec();
        session.to_display.sent(data.len());
        session.display_sent(&display.receive(&data)).unwrap();
    }
}

/// Sends requests of the program, given by object, interface, name and arguments.
fn send(session: &mut Session, requests: &[(u32, &str, &str, &[u32])]) {
    let mut output = Output::default();
    for &(id, interface, name, args) in requests {
        output.wayland(&build(id, requests_of(interface), name, args), &[]);
    }
    session.program_sent(&output.bytes).unwrap();
}

fn requests_of(interface: &str) -> &'static [wayland_server::backend::protocol::MessageDesc] {
    let child =
        |global: &str, request: usize| protocol::global(global).unwrap().requests[request].child_interface;
    match interface {
        "wl_display" => protocol::display().requests,
        "wl_surface" => child("wl_compositor", 0).unwrap().requests,
        "wl_shm_pool" => child("wl_shm", 0).unwrap().requests,
        "zwp_text_input_v3" => child("zwp_text_input_manager_v3", 1).unwrap().requests,
        "wp_viewport" => child("wp_viewporter", 1).unwrap().requests,
        "wl_data_source" => child("wl_data_device_manager", 0).unwrap().requests,
        "wl_data_device" => child("wl_data_device_manager", 1).unwrap().requests,
        "wl_buffer" => child("wl_shm", 0).unwrap().requests[0].child_interface.unwrap().requests,
        "xdg_surface" => child("xdg_wm_base", 2).unwrap().requests,
        "xdg_toplevel" => child("xdg_wm_base", 2).unwrap().requests[1].child_interface.unwrap().requests,
        "zxdg_toplevel_decoration_v1" => child("zxdg_decoration_manager_v1", 1).unwrap().requests,
        global => protocol::global(global).unwrap().requests,
    }
}

fn toplevel_events() -> &'static [MessageDesc] {
    let xdg_surface = protocol::global("xdg_wm_base").unwrap().requests[2].child_interface.unwrap();
    xdg_surface.requests[1].child_interface.unwrap().events
}

/// Everything the program has received: the object and the number of the event, and its arguments.
fn events(session: &mut Session) -> Vec<(u32, u32, Vec<u32>)> {
    let mut input = Input::default();
    input.extend(&session.to_program.bytes);
    session.to_program.clear();
    let mut events = Vec::new();
    while let Some((kind, body)) = input.next().unwrap() {
        if kind == wire::PROTOCOL {
            for message in split(&body) {
                let message = message.unwrap();
                let args = (2..message.len() / 4).map(|at| word(message, at).unwrap()).collect();
                events.push((word(message, 0).unwrap(), protocol::opcode(message).unwrap(), args));
            }
        }
    }
    events
}

fn fill(session: &mut Session, value: u8) {
    let mut output = Output::default();
    output.fill(FILE, &[value; SIZE as usize], 0, SIZE as usize, Compression::Lz4).unwrap();
    session.program_sent(&output.bytes).unwrap();
}

fn new_session() -> Session {
    let mut greeting = [0; GREETING];
    greeting[..4].copy_from_slice(&LZ4.to_le_bytes());
    Session::new(Greeting::parse(greeting).unwrap(), Rc::default())
}

/// A program with one window full of 1s that waits for its next frame.
fn start() -> (Session, Display) {
    let mut session = new_session();
    let mut display = Display::new(1);
    session.attach();
    send(&mut session, &[(1, "wl_display", "get_registry", &[REGISTRY])]);
    settle(&mut session, &mut display);
    assert_eq!(events(&mut session).len(), OFFERED.len(), "unknown globals are hidden");

    let mut output = Output::default();
    for (name, interface, id) in
        [(1, "wl_compositor", COMPOSITOR), (2, "wl_shm", SHM), (3, "xdg_wm_base", WM_BASE)]
    {
        output.wayland(&bind(REGISTRY, name, interface, 1, id), &[]);
    }
    session.program_sent(&output.bytes).unwrap();
    send(
        &mut session,
        &[
            (COMPOSITOR, "wl_compositor", "create_surface", &[SURFACE]),
            (WM_BASE, "xdg_wm_base", "get_xdg_surface", &[XDG_SURFACE, SURFACE]),
            (XDG_SURFACE, "xdg_surface", "get_toplevel", &[TOPLEVEL]),
            (TOPLEVEL, "xdg_toplevel", "set_title", &[3, u32::from_le_bytes(*b"hi\0\0")]),
            (SURFACE, "wl_surface", "commit", &[]),
        ],
    );
    settle(&mut session, &mut display);
    send(&mut session, &[(XDG_SURFACE, "xdg_surface", "ack_configure", &[display.last_serial])]);

    let mut output = Output::default();
    output.message(wire::OPEN_FILE, &[&words(&[FILE as u32, SIZE])]);
    output.wayland(&build(SHM, requests_of("wl_shm"), "create_pool", &[POOL, SIZE]), &[FILE]);
    session.program_sent(&output.bytes).unwrap();
    fill(&mut session, 1);
    send(
        &mut session,
        &[
            (POOL, "wl_shm_pool", "create_buffer", &[BUFFER, 0, WIDTH, HEIGHT, WIDTH * 4, 0]),
            (POOL, "wl_shm_pool", "destroy", &[]),
            (SURFACE, "wl_surface", "attach", &[BUFFER, 0, 0]),
            (SURFACE, "wl_surface", "frame", &[FRAME]),
            (SURFACE, "wl_surface", "commit", &[]),
        ],
    );
    settle(&mut session, &mut display);
    assert_eq!(display.shown, [None, Some(vec![1; SIZE as usize])]);
    events(&mut session);
    (session, display)
}

fn attach(session: &mut Session, first_name: u32) -> Display {
    let mut display = Display::new(first_name);
    session.attach();
    settle(session, &mut display);
    assert!(session.accepts_requests());
    display
}

#[test]
fn window_returns_with_the_same_numbers() {
    let (mut session, _) = start();
    session.detach();
    // The buffer is free for the program, but the next frame waits for a display.
    assert_eq!(events(&mut session), [(BUFFER, 0, vec![])]);

    let mut display = attach(&mut session, 40);
    assert_eq!(display.title, "hi");
    assert_eq!(display.shown, [None, Some(vec![1; SIZE as usize])]);
    assert_eq!(display.acknowledged, [4001]);
    // It keeps its size, though the display left that to the program.
    let configured = events(&mut session);
    assert_eq!(configured[1..], [(TOPLEVEL, 0, vec![WIDTH, HEIGHT, 0]), (XDG_SURFACE, 0, vec![4001])]);
    // The display must not see a serial twice.
    send(&mut session, &[(XDG_SURFACE, "xdg_surface", "ack_configure", &[4001])]);
    settle(&mut session, &mut display);
    assert_eq!(display.acknowledged, [4001]);

    assert_eq!(display.frames, [FRAME]);
    session.display_sent(&display.finish_frame()).unwrap();
    assert_eq!(events(&mut session), [(FRAME, 0, vec![0]), (1, 1, vec![FRAME])]);
    assert_eq!(display.objects.keys().copied().collect::<Vec<_>>(), [1, 2, 3, 4, 5, 6, 7, 8, 10]);
}

#[test]
fn changes_without_a_display_are_shown_later() {
    let (mut session, _) = start();
    session.detach();
    events(&mut session);
    fill(&mut session, 2);
    let callback = POOL; // its number is free again
    send(
        &mut session,
        &[
            (SURFACE, "wl_surface", "attach", &[BUFFER, 0, 0]),
            (SURFACE, "wl_surface", "commit", &[]),
            (BUFFER, "wl_buffer", "destroy", &[]),
            (1, "wl_display", "sync", &[callback]),
        ],
    );
    let expected =
        [(BUFFER, 0, vec![]), (1, 1, vec![BUFFER]), (callback, 0, vec![0]), (1, 1, vec![callback])];
    assert_eq!(events(&mut session), expected);
    // Also when the buffer is gone, and as often as needed.
    for first_name in [40, 50, 60] {
        let display = attach(&mut session, first_name);
        assert_eq!(display.shown, [None, Some(vec![2; SIZE as usize])]);
        session.detach();
    }
}

#[test]
fn buffers_share_the_pool_of_their_file() {
    let (mut session, mut display) = start();
    let (pool, first, second) = (POOL, 12, 13);
    let mut output = Output::default();
    output.message(wire::OPEN_FILE, &[&words(&[2, SIZE * 2])]);
    output.wayland(&build(SHM, requests_of("wl_shm"), "create_pool", &[pool, SIZE * 2]), &[2]);
    session.program_sent(&output.bytes).unwrap();
    send(
        &mut session,
        &[
            (pool, "wl_shm_pool", "create_buffer", &[first, 0, WIDTH, HEIGHT, WIDTH * 4, 0]),
            (pool, "wl_shm_pool", "create_buffer", &[second, SIZE, WIDTH, HEIGHT, WIDTH * 4, 0]),
        ],
    );
    let mut output = Output::default();
    let size = SIZE as usize * 2;
    output.fill(2, &vec![5; size], 0, size, Compression::Lz4).unwrap();
    session.program_sent(&output.bytes).unwrap();
    settle(&mut session, &mut display);
    session.detach();
    let mut display = attach(&mut session, 40);
    assert_eq!(display.buffers[&first], 2);
    assert_eq!(display.buffers[&second], 2);
    assert_eq!(display.pools[&pool], 2);

    // What nobody sees is sent when it is needed, with all of its content.
    assert!(display.files[&2].iter().all(|&byte| byte == 0));
    let show =
        [(SURFACE, "wl_surface", "attach", &[second, 0, 0][..]), (SURFACE, "wl_surface", "commit", &[])];
    send(&mut session, &show);
    settle(&mut session, &mut display);
    assert_eq!(display.shown.last(), Some(&Some(vec![5; SIZE as usize * 2])));
}

#[test]
fn losing_the_display_at_any_point_is_harmless() {
    for rounds in 0..4 {
        let (mut session, _) = start();
        session.detach();
        let mut display = Display::new(40);
        session.attach();
        for _ in 0..rounds {
            let data = session.to_display.bytes.to_vec();
            session.to_display.sent(data.len());
            session.display_sent(&display.receive(&data)).unwrap();
        }
        session.detach();
        let display = attach(&mut session, 50);
        assert_eq!(display.shown, [None, Some(vec![1; SIZE as usize])], "lost after {rounds} rounds");
    }
}

#[test]
fn new_window_without_a_display_is_told_its_size() {
    let (mut session, _) = start();
    session.detach();
    events(&mut session);
    let (surface, xdg_surface, toplevel) = (12, 13, 14);
    send(
        &mut session,
        &[
            (COMPOSITOR, "wl_compositor", "create_surface", &[surface]),
            (WM_BASE, "xdg_wm_base", "get_xdg_surface", &[xdg_surface, surface]),
            (xdg_surface, "xdg_surface", "get_toplevel", &[toplevel]),
            (surface, "wl_surface", "commit", &[]),
        ],
    );
    let configured = events(&mut session);
    assert_eq!(configured[0], (toplevel, 0, vec![0, 0, 0]));
    assert_eq!((configured[1].0, configured[1].1), (xdg_surface, 0));
    let serial = configured[1].2[0];
    send(&mut session, &[(xdg_surface, "xdg_surface", "ack_configure", &[serial])]);
}

#[test]
fn errors_of_the_display_end_only_its_connection() {
    let (mut session, _) = start();
    let mut output = Output::default();
    let text = [words(&[1, 20 + 4, 1, 0, 4]), b"bad\0".to_vec()].concat();
    let mut message = text;
    let length = message.len() as u32;
    message[4..8].copy_from_slice(&(length << 16).to_le_bytes());
    output.wayland(&message, &[]);
    assert!(session.display_sent(&output.bytes).unwrap_err().to_string().contains("bad"));
    session.detach();
    attach(&mut session, 40);
}

// More objects of the program
const SEAT: u32 = 12;
const DATA_MANAGER: u32 = 13;
const TEXT_MANAGER: u32 = 14;
const DATA_DEVICE: u32 = 15;
const TEXT_INPUT: u32 = 16;
const COPIED: u32 = 17;
const UNUSED: u32 = 18;

/// The program can also enter text, and has copied something.
fn start_with_input() -> (Session, Display) {
    let (mut session, mut display) = start();
    let mut output = Output::default();
    let globals =
        [(4, "wl_seat", SEAT), (5, "wl_data_device_manager", DATA_MANAGER), (6, OFFERED[5], TEXT_MANAGER)];
    for (name, interface, id) in globals {
        output.wayland(&bind(REGISTRY, name, interface, 1, id), &[]);
    }
    session.program_sent(&output.bytes).unwrap();
    let text = [2, u32::from_le_bytes(*b"t\0\0\0")];
    send(
        &mut session,
        &[
            (DATA_MANAGER, "wl_data_device_manager", "get_data_device", &[DATA_DEVICE, SEAT]),
            (TEXT_MANAGER, "zwp_text_input_manager_v3", "get_text_input", &[TEXT_INPUT, SEAT]),
            (DATA_MANAGER, "wl_data_device_manager", "create_data_source", &[COPIED]),
            (COPIED, "wl_data_source", "offer", &text),
            (DATA_DEVICE, "wl_data_device", "set_selection", &[COPIED, 1]),
            (DATA_MANAGER, "wl_data_device_manager", "create_data_source", &[UNUSED]),
            (UNUSED, "wl_data_source", "offer", &text),
        ],
    );
    settle(&mut session, &mut display);
    events(&mut session);
    (session, display)
}

fn display_sends(session: &mut Session, display: &Display, id: u32, event: &str, args: &[u32]) {
    let mut output = Output::default();
    display.send(&mut output, id, event, args);
    session.display_sent(&output.bytes).unwrap();
}

#[test]
fn text_is_accepted_after_reconnecting() {
    const LEAVE: u32 = 1;
    const DONE: u32 = 5;
    let commit = |session: &mut Session| {
        send(session, &[(TEXT_INPUT, "zwp_text_input_v3", "commit", &[])]);
    };
    let (mut session, mut display) = start_with_input();
    display_sends(&mut session, &display, TEXT_INPUT, "enter", &[SURFACE]);
    commit(&mut session);
    commit(&mut session);
    settle(&mut session, &mut display);
    events(&mut session);
    display_sends(&mut session, &display, TEXT_INPUT, "done", &[2]);
    assert_eq!(events(&mut session), [(TEXT_INPUT, DONE, vec![2])]);

    session.detach();
    assert!(events(&mut session).contains(&(TEXT_INPUT, LEAVE, vec![SURFACE])));
    commit(&mut session); // in answer to that
    for (first_name, total) in [(40, 4), (50, 5)] {
        let mut display = attach(&mut session, first_name);
        commit(&mut session);
        settle(&mut session, &mut display);
        events(&mut session);
        // This display has only seen one, but the program counts all of them.
        display_sends(&mut session, &display, TEXT_INPUT, "done", &[1]);
        assert_eq!(events(&mut session), [(TEXT_INPUT, DONE, vec![total])]);
        session.detach();
    }
}

#[test]
fn copied_content_does_not_replace_newer_one() {
    const SELECTION: u32 = 5;
    const CANCELLED: u32 = 2;
    let (mut session, _) = start_with_input();
    session.detach();
    let received = events(&mut session);
    assert!(received.contains(&(COPIED, CANCELLED, vec![])));
    assert!(received.contains(&(DATA_DEVICE, SELECTION, vec![0])));
    let mut display = attach(&mut session, 40);
    assert!(!display.objects.contains_key(&COPIED));
    assert!(display.objects.contains_key(&UNUSED));
    // The program gets rid of what was cancelled, and the number is free at once.
    events(&mut session);
    send(&mut session, &[(COPIED, "wl_data_source", "destroy", &[])]);
    settle(&mut session, &mut display);
    assert_eq!(events(&mut session), [(1, 1, vec![COPIED])]);
}

#[test]
fn offers_of_each_display_have_their_own_numbers() {
    use protocol::DISPLAY_IDS;
    const DATA_OFFER: u32 = 0;
    const SELECTION: u32 = 5;
    let (mut session, mut display) = start_with_input();
    let offer = |session: &mut Session, display: &mut Display| {
        let interface =
            protocol::global("wl_data_device_manager").unwrap().requests[1].child_interface.unwrap();
        display.objects.insert(DISPLAY_IDS, interface.events[0].child_interface.unwrap());
        display_sends(session, display, DATA_DEVICE, "data_offer", &[DISPLAY_IDS]);
        display_sends(session, display, DATA_DEVICE, "selection", &[DISPLAY_IDS]);
    };
    offer(&mut session, &mut display);
    let expected = |id| [(DATA_DEVICE, DATA_OFFER, vec![id]), (DATA_DEVICE, SELECTION, vec![id])];
    assert_eq!(events(&mut session), expected(DISPLAY_IDS));
    session.detach();
    let mut display = attach(&mut session, 40);
    events(&mut session);
    // The program still has the earlier one.
    offer(&mut session, &mut display);
    assert_eq!(events(&mut session), expected(DISPLAY_IDS + 1));

    // It pastes from the new one, under the display's own number, and destroys the old one.
    let offers = display.objects[&DISPLAY_IDS].requests;
    let mut output = Output::default();
    output.wayland(&build(DISPLAY_IDS, offers, "destroy", &[]), &[]);
    output.wayland(&build(DISPLAY_IDS + 1, offers, "destroy", &[]), &[]);
    session.program_sent(&output.bytes).unwrap();
    settle(&mut session, &mut display);
    assert!(!display.objects.contains_key(&DISPLAY_IDS));
}

#[test]
fn several_registries_are_restored() {
    let (mut session, mut display) = start();
    let second = POOL; // its number is free
    send(&mut session, &[(1, "wl_display", "get_registry", &[second])]);
    settle(&mut session, &mut display);
    let announced = events(&mut session);
    assert!(announced.len() == OFFERED.len() && announced.iter().all(|event| event.0 == second));
    session.detach();
    events(&mut session);
    let display = attach(&mut session, 40);
    assert_eq!(display.objects[&second].name, "wl_registry");
    // The program already knows what there is.
    assert!(events(&mut session).iter().all(|event| event.0 != second && event.0 != REGISTRY));
}

/// As xwayland-satellite does for X11 programs.
#[test]
fn scaled_window_keeps_its_size() {
    let (viewporter, viewport, surface, orphan) = (12, 13, 14, 15);
    let (mut session, mut display) = start();
    let mut output = Output::default();
    output.wayland(&bind(REGISTRY, 7, "wp_viewporter", 1, viewporter), &[]);
    session.program_sent(&output.bytes).unwrap();
    send(
        &mut session,
        &[
            (viewporter, "wp_viewporter", "get_viewport", &[viewport, SURFACE]),
            (viewport, "wp_viewport", "set_destination", &[2, 1]),
            (COMPOSITOR, "wl_compositor", "create_surface", &[surface]),
            (viewporter, "wp_viewporter", "get_viewport", &[orphan, surface]),
            (surface, "wl_surface", "destroy", &[]),
        ],
    );
    settle(&mut session, &mut display);
    // The number of the surface is used by another one that is newer than the viewport.
    send(&mut session, &[(COMPOSITOR, "wl_compositor", "create_surface", &[surface])]);
    settle(&mut session, &mut display);
    session.detach();
    events(&mut session);
    let mut display = attach(&mut session, 40);
    assert!(events(&mut session).contains(&(TOPLEVEL, 0, vec![2, 1, 0])));
    assert!(display.objects.contains_key(&viewport) && !display.objects.contains_key(&orphan));
    send(&mut session, &[(orphan, "wp_viewport", "destroy", &[])]);
    settle(&mut session, &mut display);
    assert_eq!(events(&mut session), [(1, 1, vec![orphan])]);
}

/// A program that has been offered everything in `OFFERED_ALONE`.
fn start_alone() -> Session {
    let mut session = new_session();
    send(&mut session, &[(1, "wl_display", "get_registry", &[REGISTRY])]);
    let offered: Vec<_> = events(&mut session).iter().map(|event| (event.0, event.1, event.2[0])).collect();
    let all = 1..=protocol::OFFERED_ALONE.len() as u32;
    assert_eq!(offered, all.map(|name| (REGISTRY, 0, name)).collect::<Vec<_>>());
    session
}

fn bind_offered(session: &mut Session, interface: &str, id: u32) {
    let (&(_, version), name) =
        protocol::OFFERED_ALONE.iter().zip(1..).find(|((offered, _), _)| *offered == interface).unwrap();
    let mut output = Output::default();
    output.wayland(&bind(REGISTRY, name, interface, version, id), &[]);
    session.program_sent(&output.bytes).unwrap();
}

#[test]
fn program_starts_without_a_display() {
    let (decorations, decoration, pool, buffer) = (9, 10, 11, 12);
    let mut session = start_alone();
    bind_offered(&mut session, "wl_compositor", COMPOSITOR);
    bind_offered(&mut session, "wl_shm", SHM);
    bind_offered(&mut session, "xdg_wm_base", WM_BASE);
    assert_eq!(events(&mut session), [(SHM, 0, vec![0]), (SHM, 0, vec![1])]);
    send(
        &mut session,
        &[
            (COMPOSITOR, "wl_compositor", "create_surface", &[SURFACE]),
            (WM_BASE, "xdg_wm_base", "get_xdg_surface", &[XDG_SURFACE, SURFACE]),
            (XDG_SURFACE, "xdg_surface", "get_toplevel", &[TOPLEVEL]),
        ],
    );
    // The display that comes later does not have this one.
    bind_offered(&mut session, "zxdg_decoration_manager_v1", decorations);
    send(
        &mut session,
        &[
            (decorations, "zxdg_decoration_manager_v1", "get_toplevel_decoration", &[decoration, TOPLEVEL]),
            (decoration, "zxdg_toplevel_decoration_v1", "set_mode", &[2]),
            (SURFACE, "wl_surface", "commit", &[]),
        ],
    );
    let configured = events(&mut session);
    assert!(configured.contains(&(TOPLEVEL, 0, vec![0, 0, 0])), "{configured:?}");
    let serial = &configured.iter().find(|event| event.0 == XDG_SURFACE).unwrap().2;
    send(&mut session, &[(XDG_SURFACE, "xdg_surface", "ack_configure", serial)]);

    let mut output = Output::default();
    output.message(wire::OPEN_FILE, &[&words(&[FILE as u32, SIZE])]);
    output.wayland(&build(SHM, requests_of("wl_shm"), "create_pool", &[pool, SIZE]), &[FILE]);
    session.program_sent(&output.bytes).unwrap();
    fill(&mut session, 1);
    send(
        &mut session,
        &[
            (pool, "wl_shm_pool", "create_buffer", &[buffer, 0, WIDTH, HEIGHT, WIDTH * 4, 0]),
            (SURFACE, "wl_surface", "attach", &[buffer, 0, 0]),
            (SURFACE, "wl_surface", "commit", &[]),
        ],
    );
    events(&mut session);

    let mut display = attach(&mut session, 40);
    assert_eq!(display.shown.last(), Some(&Some(vec![1; SIZE as usize])));
    assert!(display.objects.contains_key(&TOPLEVEL) && !display.objects.contains_key(&decoration));
    let shown = events(&mut session);
    assert!(shown.contains(&(TOPLEVEL, 0, vec![WIDTH, HEIGHT, 0])));
    assert!(shown.contains(&(decoration, 0, vec![1])), "the program has to draw the title bar now");
    // The program may go on using what the display lacks.
    send(&mut session, &[(decoration, "zxdg_toplevel_decoration_v1", "destroy", &[])]);
    settle(&mut session, &mut display);
    assert_eq!(events(&mut session), [(1, 1, vec![decoration])]);

    // Using more of it leaves no gap in the numbers that the display sees.
    let (more, another) = (buffer + 1, buffer + 2);
    bind_offered(&mut session, "zxdg_decoration_manager_v1", more);
    send(&mut session, &[(COMPOSITOR, "wl_compositor", "create_surface", &[another])]);
    settle(&mut session, &mut display);
    assert_eq!(events(&mut session), []);
    assert!(display.objects.contains_key(&another) && !display.objects.contains_key(&more));
}

#[test]
fn screen_is_described_without_a_display() {
    let (output, manager, logical) = (3, 4, 5);
    let mut session = start_alone();
    bind_offered(&mut session, "wl_output", output);
    let described = events(&mut session);
    assert!(described.contains(&(output, 1, vec![3, 3840, 2160, 60_000])), "{described:?}");
    assert!(described.contains(&(output, 3, vec![2])));
    assert_eq!(described.last(), Some(&(output, 2, vec![])));
    bind_offered(&mut session, "zxdg_output_manager_v1", manager);
    send(&mut session, &[(manager, "zxdg_output_manager_v1", "get_xdg_output", &[logical, output])]);
    assert!(events(&mut session).contains(&(logical, 1, vec![1920, 1080])));
}

#[test]
fn screen_size_follows_a_display_without_xdg_output() {
    let (output, manager, logical) = (3, 4, 5);
    let mut session = start_alone();
    bind_offered(&mut session, "wl_output", output);
    bind_offered(&mut session, "zxdg_output_manager_v1", manager);
    send(&mut session, &[(manager, "zxdg_output_manager_v1", "get_xdg_output", &[logical, output])]);
    events(&mut session);
    let display = attach(&mut session, 40);
    events(&mut session);
    display_sends(&mut session, &display, output, "mode", &[1, 1600, 3462, 60_000]);
    display_sends(&mut session, &display, output, "scale", &[2]);
    display_sends(&mut session, &display, output, "done", &[]);
    let described = events(&mut session);
    assert!(described.contains(&(logical, 1, vec![800, 1731])), "{described:?}");
}

#[test]
fn display_leaves_before_it_says_what_it_offers() {
    let mut session = new_session();
    session.attach();
    send(&mut session, &[(1, "wl_display", "get_registry", &[REGISTRY])]);
    assert_eq!(events(&mut session), []);
    session.detach();
    assert_eq!(events(&mut session).len(), protocol::OFFERED_ALONE.len());
}

#[test]
fn only_resizable_windows_stay_maximized() {
    for (size, maximized) in [(WIDTH, false), (WIDTH + 1, true)] {
        let (mut session, _) = start();
        send(
            &mut session,
            &[
                (TOPLEVEL, "xdg_toplevel", "set_min_size", &[WIDTH, HEIGHT]),
                (TOPLEVEL, "xdg_toplevel", "set_max_size", &[size, HEIGHT]),
            ],
        );
        let mut output = Output::default();
        let events = toplevel_events();
        output.wayland(&build(TOPLEVEL, events, "configure", &[WIDTH, HEIGHT, 4, 1]), &[]);
        session.display_sent(&output.bytes).unwrap();
        session.detach();
        assert_eq!(attach(&mut session, 40).maximized, maximized);
    }
}

#[test]
fn placeholders_are_not_mistaken_for_objects() {
    let (mut session, _) = start();
    session.detach();
    let mut display = attach(&mut session, 40);
    events(&mut session);
    // Programs take free numbers in any order.
    let (high, low) = (display.next + 5, display.next + 3);
    send(
        &mut session,
        &[
            (COMPOSITOR, "wl_compositor", "create_surface", &[high]),
            (COMPOSITOR, "wl_compositor", "create_surface", &[low]),
        ],
    );
    settle(&mut session, &mut display);
    assert_eq!(events(&mut session), []);
    assert!(display.objects.contains_key(&high) && display.objects.contains_key(&low));
}

#[test]
fn number_of_a_closed_window_is_not_a_parent() {
    let (surface, xdg_surface, toplevel) = (12, 13, 14);
    let (mut session, mut display) = start();
    send(
        &mut session,
        &[
            (COMPOSITOR, "wl_compositor", "create_surface", &[surface]),
            (WM_BASE, "xdg_wm_base", "get_xdg_surface", &[xdg_surface, surface]),
            (xdg_surface, "xdg_surface", "get_toplevel", &[toplevel]),
            (TOPLEVEL, "xdg_toplevel", "set_parent", &[toplevel]),
            (toplevel, "xdg_toplevel", "destroy", &[]),
        ],
    );
    settle(&mut session, &mut display);
    send(&mut session, &[(COMPOSITOR, "wl_compositor", "create_surface", &[toplevel])]);
    settle(&mut session, &mut display);
    session.detach();
    // The display would have complained about the wrong kind of object.
    let mut sent = Input::default();
    session.attach();
    let mut display = Display::new(40);
    while !session.to_display.bytes.is_empty() {
        let data = session.to_display.bytes.to_vec();
        session.to_display.sent(data.len());
        sent.extend(if display.greeted { &data } else { &data[GREETING..] });
        session.display_sent(&display.receive(&data)).unwrap();
    }
    let set_parent = build(TOPLEVEL, requests_of("xdg_toplevel"), "set_parent", &[toplevel]);
    while let Some((kind, body)) = sent.next().unwrap() {
        assert!(kind != wire::PROTOCOL || split(&body).all(|message| message.unwrap() != set_parent));
    }
}

#[test]
fn drag_ends_with_the_display() {
    const CANCELLED: u32 = 2;
    let (mut session, mut display) = start_with_input();
    send(&mut session, &[(DATA_DEVICE, "wl_data_device", "start_drag", &[UNUSED, SURFACE, 0, 1])]);
    settle(&mut session, &mut display);
    session.detach();
    assert!(events(&mut session).contains(&(UNUSED, CANCELLED, vec![])));
}

#[test]
fn unanswered_questions_are_answered_first() {
    let (shm, callback, registry) = (12, 13, 14);
    let (mut session, _) = start();
    let mut output = Output::default();
    output.wayland(&bind(REGISTRY, 2, "wl_shm", 1, shm), &[]);
    session.program_sent(&output.bytes).unwrap();
    send(
        &mut session,
        &[(1, "wl_display", "get_registry", &[registry]), (1, "wl_display", "sync", &[callback])],
    );
    session.detach();
    let received: Vec<u32> = events(&mut session).iter().map(|event| event.0).collect();
    let done = received.iter().position(|&id| id == callback).unwrap();
    let before = |id| received[..done].iter().filter(|&&other| other == id).count();
    assert_eq!((before(shm), before(registry)), (2, OFFERED.len()));
}

#[test]
fn window_maximized_without_a_display_stays_so() {
    let (mut session, _) = start();
    session.detach();
    send(&mut session, &[(TOPLEVEL, "xdg_toplevel", "set_maximized", &[])]);
    assert!(attach(&mut session, 40).maximized);
    session.detach();
    send(&mut session, &[(TOPLEVEL, "xdg_toplevel", "unset_maximized", &[])]);
    assert!(!attach(&mut session, 50).maximized);
}

#[test]
fn large_files_are_sent_in_pieces() {
    let content: Vec<u8> = (0..700_000u32).map(|at| at as u8).collect();
    let mut output = Output::default();
    output.fill(FILE, &content, 0, content.len(), Compression::None).unwrap();
    let mut input = Input::default();
    input.extend(&output.bytes);
    let mut received = vec![0; content.len()];
    let mut pieces = 0;
    while let Some((kind, body)) = input.next().unwrap() {
        wire::change(&mut received, kind, &body[4..], Compression::None).unwrap();
        pieces += 1;
    }
    assert!(received == content && pieces == 3);
}

/// Programs may go on drawing in a menu that we have closed.
#[test]
fn closed_menu_does_not_hold_up_the_others() {
    let (surface, xdg_surface, popup, positioner) = (12, 13, 14, 15);
    let (mut session, mut display) = start();
    let draw: [(u32, &str, &str, &[u32]); 2] =
        [(surface, "wl_surface", "attach", &[BUFFER, 0, 0]), (surface, "wl_surface", "commit", &[])];
    send(
        &mut session,
        &[
            (COMPOSITOR, "wl_compositor", "create_surface", &[surface]),
            (WM_BASE, "xdg_wm_base", "get_xdg_surface", &[xdg_surface, surface]),
            (WM_BASE, "xdg_wm_base", "create_positioner", &[popup]),
            (xdg_surface, "xdg_surface", "get_popup", &[positioner, XDG_SURFACE, popup]),
        ],
    );
    send(&mut session, &draw);
    settle(&mut session, &mut display);
    session.detach();
    send(&mut session, &draw);
    attach(&mut session, 40); // checks that the program can go on
}

#[test]
fn user_can_end_the_program() {
    let (mut session, _) = start();
    let mut output = Output::default();
    let args = [&[1, 0][..], &protocol::text("quit by the user")].concat();
    output.wayland(&build(1, protocol::display().events, "error", &args), &[]);
    assert!(session.display_sent(&output.bytes).is_err());
    assert!(session.quit);
}
