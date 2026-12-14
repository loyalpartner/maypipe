//! Puts remote programs' tray icons in the Mac menu bar.
//!
//! Linux programs look for a tray manager (StatusNotifierWatcher) on the session bus and register
//! their icons there. Each connection has a process of its own (with multiplexing, the shared
//! background process, see `shared.rs`) that joins the remote bus over ssh to be that manager. If
//! there already is one, it only reads from it.
//!
//! Without ssh, the remote server forwards a bus used only by our programs, so everything on it is
//! ours, and there is no script to ask.
//!
//! With ssh, the remote desktop uses the same bus, so only programs started through this connection
//! are shown, recognized by the environment variable `MAYPIPE_SESSION`.

mod ui;

use std::{
    collections::{HashMap, HashSet, VecDeque},
    convert::Infallible,
    ffi::OsString,
    io::{self, BufRead, BufReader, Write},
    os::{
        fd::{AsFd, OwnedFd},
        unix::net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver, Sender},
};

use ibus::dbus::{self, AnyError, Client, Message, Target, BUS};
use objc2::MainThreadMarker;
use zvariant::{ObjectPath, OwnedValue, Value};

use crate::{
    args, display,
    remote::{app_info, shared},
};

/// The main process starts the tray process with this as the first argument, followed by the
/// session directory and the ssh arguments.
pub const SUBCOMMAND: &str = "__tray";

const SESSION: &str = "MAYPIPE_SESSION";

const WATCHER: Target = Target {
    service: "org.kde.StatusNotifierWatcher",
    path: "/StatusNotifierWatcher",
    interface: "org.kde.StatusNotifierWatcher",
};
const ITEM: &str = "org.kde.StatusNotifierItem";
const DEFAULT_ITEM_PATH: &str = "/StatusNotifierItem";
const MENU: &str = "com.canonical.dbusmenu";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
/// Lets the desktop's own tray take over once it starts, instead of competing with it.
const ALLOW_REPLACEMENT: u32 = 1;
const NAME_ACQUIRED: u32 = 1;

type Properties = HashMap<String, OwnedValue>;

/// An icon's identity: bus name plus object path, such as `:1.5/StatusNotifierItem`.
pub type Key = String;

#[derive(Debug, Clone, PartialEq)]
pub enum Icon {
    /// Width, height and RGBA pixels
    Pixels(usize, usize, Vec<u8>),
    /// The content of the icon file, encoded as base64
    File(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct MenuEntry {
    pub id: i32,
    /// Separators have no text
    pub label: Option<String>,
    pub enabled: bool,
    pub checked: bool,
    pub children: Vec<MenuEntry>,
}

pub enum Event {
    Bus(Message),
    /// One line of the remote script's answer, see `remote_tray.sh`
    Answer(String),
    Click {
        key: Key,
        wants_menu: bool,
    },
    Pick {
        key: Key,
        id: i32,
    },
    Disconnected,
}

/// Calls waiting for the bus to answer.
enum Call {
    RequestName,
    ListItems,
    ItemOwner(Key),
    Process(Question),
    Properties(Key),
    Activate(Key),
    PrepareMenu(Key),
    Menu(Key),
}

/// Asking where a program was started from, and what for.
enum Question {
    ShowItem(Key),
    /// A program asked whether there is a tray
    HasTray(Message),
}

/// Questions waiting for the remote script to answer.
enum Request {
    Session(Question),
    Icon(Key),
}

struct Item {
    /// The signal only contains this name
    owner: String,
    /// The names the program gives itself; the first is shown
    names: Vec<String>,
    menu: Option<String>,
    only_menu: bool,
    /// Fetching properties or the icon file. Only once at a time, so that a late answer does not
    /// replace a newer one
    loading: bool,
    /// Something changed while fetching, so fetch again afterwards
    stale: bool,
}

impl Item {
    fn new(owner: String) -> Self {
        Self { owner, names: Vec::new(), menu: None, only_menu: false, loading: false, stale: false }
    }

    fn name(&self) -> String {
        self.names.first().cloned().unwrap_or_default()
    }
}

struct Tray {
    bus: Client,
    /// Running `remote_tray.sh`; absent without ssh
    script: Option<UnixStream>,
    session: String,
    /// There is an icon to show; tells the main thread to start AppKit
    shown: Sender<()>,
    /// Our own name on the bus
    name: String,
    calls: HashMap<u32, Call>,
    requests: VecDeque<Request>,
    /// Whether we are the manager
    watching: bool,
    /// All icons ever registered, including those of programs started elsewhere. Some programs do
    /// not register again when we take over as manager, so these are always kept
    registered: Vec<Key>,
    other_hosts: HashSet<String>,
    items: HashMap<Key, Item>,
}

/// Starts the tray process. If no program uses the tray, it just waits in the background. Without
/// ssh, `ssh` is empty and `bus` is a socket connected to the bus. `session` is what marks the
/// programs, by default the name of the directory.
pub fn spawn(
    session_dir: &Path,
    ssh: &[OsString],
    bus: Option<UnixStream>,
    session: Option<&str>,
) -> io::Result<Child> {
    Command::new(std::env::current_exe()?)
        .envs(session.map(|session| (SESSION, session)))
        .arg(SUBCOMMAND)
        .arg(session_dir)
        .args(ssh)
        .stdin(bus.map_or_else(Stdio::null, |bus| OwnedFd::from(bus).into()))
        .stdout(Stdio::null())
        .spawn()
}

/// Without ssh, starts a tray process for every bus connection the remote side forwards.
///
/// The remote server only requests authentication from the bus; the bus's answer and everything
/// after it is passed on unchanged. The remote side has to send first: the tunnel only opens a
/// connection when its first data arrives.
pub fn accept_buses(listener: UnixListener, session_dir: &Path) {
    for stream in listener.incoming() {
        match stream.and_then(|stream| spawn(session_dir, &[], Some(stream), None)) {
            Ok(mut child) => drop(std::thread::spawn(move || child.wait())),
            Err(err) => tracing::error!("failed to start the tray process: {err}"),
        }
    }
}

/// Entry point of the tray process.
pub fn run(args: Vec<OsString>) -> Result<Infallible, AnyError> {
    let mtm = MainThreadMarker::new().expect("main runs on the main thread");
    let [session_dir, ssh @ ..] = &args[..] else { return Err("missing session directory".into()) };
    std::thread::spawn(display::exit_with_parent);

    let (events, inbox) = mpsc::channel();
    let (shown, first_item) = mpsc::channel();
    let tray = match Tray::connect(Path::new(session_dir), ssh, &events, shown) {
        Ok(tray) => tray,
        Err(err) => {
            // Hosts without systemd or a session bus, or that need a password, simply get no tray.
            tracing::error!("cannot reach the remote session bus, so no tray icons are shown: {err}");
            std::process::exit(0);
        }
    };
    std::thread::spawn(move || {
        tray.run(&inbox);
        std::process::exit(0);
    });
    // Start AppKit only when there is an icon to show.
    let _ = first_item.recv();
    ui::run(mtm, events, session_dir.into())
}

/// With multiplexing the background process is responsible for the tray, and also always shows an
/// icon of maypipe's own.
pub fn run_shared(session_dir: PathBuf, address: &str, ssh: &[OsString]) -> Result<Infallible, AnyError> {
    let mtm = MainThreadMarker::new().expect("main runs on the main thread");
    let (events, inbox) = mpsc::channel();
    let (dir, ssh, sender) = (session_dir.clone(), ssh.to_vec(), events.clone());
    std::thread::spawn(move || {
        match Tray::connect(&dir, &ssh, &sender, mpsc::channel().0) {
            Ok(tray) => tray.run(&inbox),
            Err(err) => {
                tracing::debug!("cannot reach the remote session bus, so no program icons are shown: {err}")
            }
        }
        // The connection can be shared without a tray too.
        shared::wait_until_disconnected();
        std::process::exit(0);
    });
    ui::show_connection(address);
    ui::run(mtm, events, session_dir)
}

fn start_bus(ssh: &[OsString], events: Sender<Event>) -> Result<Client, AnyError> {
    let stream = if ssh.is_empty() {
        // The remote server requests authentication, see `accept_buses`.
        UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?)
    } else {
        let stream = start_ssh(ssh, "systemd-stdio-bridge --user")?;
        dbus::request_login(&stream)?;
        stream
    };
    let bus = Client::new(stream.try_clone()?);
    let mut reader = BufReader::new(stream);
    dbus::connect(&mut reader, &bus)?;
    std::thread::spawn(move || {
        while let Ok(Some(message)) = dbus::read_message(&mut reader) {
            let _ = events.send(Event::Bus(message));
        }
        let _ = events.send(Event::Disconnected);
    });
    Ok(bus)
}

fn start_script(ssh: &[OsString], events: Sender<Event>) -> io::Result<UnixStream> {
    const READY: &str = "maypipe-ready";
    let script = args::inline_script(&format!("echo {READY}\n{}", include_str!("remote_tray.sh")));
    let stream = start_ssh(ssh, &script)?;
    let lines = BufReader::new(stream.try_clone()?).lines().map_while(Result::ok);
    std::thread::spawn(move || {
        // The remote shell's startup files may print something first.
        for line in lines.skip_while(|line| line != READY).skip(1) {
            let _ = events.send(Event::Answer(line));
        }
        let _ = events.send(Event::Disconnected);
    });
    Ok(stream)
}

/// Runs a command on the remote side and returns a socket connected to its input and output.
fn start_ssh(ssh: &[OsString], command: &str) -> io::Result<UnixStream> {
    let (ours, theirs) = UnixStream::pair()?;
    let mut child = app_info::ssh_command(ssh)
        .ok_or(io::ErrorKind::InvalidInput)?
        .arg(command)
        .stdin(OwnedFd::from(theirs.try_clone()?))
        .stdout(OwnedFd::from(theirs))
        .stderr(Stdio::null())
        .spawn()?;
    std::thread::spawn(move || child.wait());
    Ok(ours)
}

impl Tray {
    fn connect(
        session_dir: &Path,
        ssh: &[OsString],
        events: &Sender<Event>,
        shown: Sender<()>,
    ) -> Result<Self, AnyError> {
        let name = || session_dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let session = std::env::var(SESSION).unwrap_or_else(|_| name());
        let bus = start_bus(ssh, events.clone())?;
        let script = (!ssh.is_empty()).then(|| start_script(ssh, events.clone())).transpose()?;
        Ok(Self::new(bus, script, session, shown))
    }

    fn new(bus: Client, script: Option<UnixStream>, session: String, shown: Sender<()>) -> Self {
        Self {
            bus,
            script,
            session,
            shown,
            name: String::new(),
            calls: HashMap::new(),
            requests: VecDeque::new(),
            watching: false,
            registered: Vec::new(),
            other_hosts: HashSet::new(),
            items: HashMap::new(),
        }
    }

    /// Handles events until the connection closes.
    fn run(mut self, inbox: &Receiver<Event>) {
        if let Err(err) = self.watch() {
            tracing::debug!("cannot become the tray manager: {err}");
            return;
        }
        for event in inbox {
            // A message that cannot be handled does not affect other icons; a lost connection is
            // reported separately.
            let result = match event {
                Event::Bus(message) => self.receive(message),
                Event::Answer(line) => self.answered(line),
                Event::Click { key, wants_menu } => self.click(key, wants_menu),
                Event::Pick { key, id } => self.pick(&key, id),
                Event::Disconnected => break,
            };
            if let Err(err) = result {
                tracing::debug!("failed to handle a tray message: {err}");
            }
        }
        self.items.keys().for_each(|key| ui::remove(key.clone()));
    }

    fn watch(&mut self) -> Result<(), AnyError> {
        for rule in [
            format!("type='signal',interface='{ITEM}'"),
            format!("type='signal',interface='{}'", WATCHER.interface),
            format!("type='signal',sender='{}',member='NameOwnerChanged'", BUS.service),
        ] {
            self.bus.call(&BUS, "AddMatch", &(rule,))?;
        }
        self.call(&BUS, "RequestName", &(WATCHER.service, ALLOW_REPLACEMENT), Call::RequestName)
    }

    fn call<B: serde::Serialize + zvariant::DynamicType>(
        &mut self,
        target: &Target,
        member: &str,
        body: &B,
        call: Call,
    ) -> Result<(), AnyError> {
        let serial = self.bus.call(target, member, body)?;
        self.calls.insert(serial, call);
        Ok(())
    }

    fn ask(&mut self, line: &str, request: Request) -> Result<(), AnyError> {
        let Some(script) = &mut self.script else {
            // Everything on the bus is ours, but there is no way to look up icon files.
            let answer = match request {
                Request::Session(_) => self.session.clone(),
                Request::Icon(_) => String::new(),
            };
            return self.resolve(request, answer);
        };
        script.write_all(line.as_bytes())?;
        self.requests.push_back(request);
        Ok(())
    }

    fn receive(&mut self, message: Message) -> Result<(), AnyError> {
        if self.name.is_empty() {
            // the bus's first answer is the one addressed to us
            self.name.clone_from(&message.destination);
        }
        match message.kind {
            dbus::METHOD_CALL => self.serve(message),
            dbus::SIGNAL => self.signalled(&message),
            dbus::METHOD_RETURN | dbus::ERROR => match self.calls.remove(&message.reply_to) {
                Some(call) => self.returned(call, &message),
                None => Ok(()),
            },
            _ => Ok(()),
        }
    }

    // ---- Being the manager ----

    /// A program registers an icon or asks about the tray.
    fn serve(&mut self, call: Message) -> Result<(), AnyError> {
        match call.member.as_str() {
            "RegisterStatusNotifierItem" => {
                let key = item_key(&call.body::<(String,)>()?.0, &call.sender);
                self.bus.reply(&call, &())?;
                if !self.registered.contains(&key) {
                    self.announce("StatusNotifierItemRegistered", &key)?;
                }
                self.add_item(key)
            }
            "RegisterStatusNotifierHost" => {
                self.other_hosts.insert(call.sender.clone());
                self.bus.reply(&call, &())
            }
            "Get" | "GetAll" if self.other_hosts.is_empty() => {
                let caller = call.sender.clone();
                self.find_session(&caller, Question::HasTray(call))
            }
            "Get" | "GetAll" => self.describe(&call, true),
            "Introspect" => self.bus.reply(&call, &(include_str!("tray_watcher.xml"),)),
            "Ping" => self.bus.reply(&call, &()),
            _ => self.bus.reply_unknown(&call),
        }
    }

    /// `has_tray`: whether a registered icon will be shown anywhere. Programs use this to decide
    /// whether closing the window quits or hides in the tray.
    fn describe(&self, call: &Message, has_tray: bool) -> Result<(), AnyError> {
        let mut properties = HashMap::from([
            ("IsStatusNotifierHostRegistered", Value::from(has_tray)),
            ("ProtocolVersion", Value::from(0i32)),
            ("RegisteredStatusNotifierItems", Value::from(self.registered.clone())),
        ]);
        if call.member == "GetAll" {
            return self.bus.reply(call, &(properties,));
        }
        let (_, name) = call.body::<(String, String)>()?;
        match properties.remove(name.as_str()) {
            Some(value) => self.bus.reply(call, &(value,)),
            None => self.bus.reply_unknown(call),
        }
    }

    fn announce(&self, member: &str, key: &str) -> Result<(), AnyError> {
        self.bus.signal(None, &ObjectPath::try_from(WATCHER.path)?, WATCHER.interface, member, &(key,))
    }

    // ---- Signals and answers ----

    fn signalled(&mut self, signal: &Message) -> Result<(), AnyError> {
        match signal.member.as_str() {
            "NameOwnerChanged" => {
                let (name, _, owner) = signal.body::<(String, String, String)>()?;
                if name == WATCHER.service {
                    return self.watcher_changed(&owner);
                }
                if owner.is_empty() {
                    self.other_hosts.remove(&name);
                    self.remove_items(&name)?;
                }
                Ok(())
            }
            "StatusNotifierItemRegistered" if !self.watching => {
                self.add_item(item_key(&signal.body::<(String,)>()?.0, &signal.sender))
            }
            "StatusNotifierItemUnregistered" if !self.watching => {
                let key = item_key(&signal.body::<(String,)>()?.0, &signal.sender);
                self.registered.retain(|other| *other != key);
                self.remove_item(&key);
                Ok(())
            }
            member if member.starts_with("New") => {
                let same = |(key, item): (&Key, &Item)| {
                    (item.owner == signal.sender && path_of(key) == signal.path).then(|| key.clone())
                };
                match self.items.iter().find_map(same) {
                    Some(key) => self.load(key),
                    None => Ok(()),
                }
            }
            _ => Ok(()),
        }
    }

    fn watcher_changed(&mut self, owner: &str) -> Result<(), AnyError> {
        self.other_hosts.clear();
        self.watching = owner == self.name;
        if !self.watching && !owner.is_empty() {
            return self.follow_watcher();
        }
        Ok(())
    }

    /// Someone else is the manager; read the icons from it.
    fn follow_watcher(&mut self) -> Result<(), AnyError> {
        self.bus.call(&WATCHER, "RegisterStatusNotifierHost", &(&self.name,))?;
        let properties = Target { interface: PROPERTIES, ..WATCHER };
        let name = (WATCHER.interface, "RegisteredStatusNotifierItems");
        self.call(&properties, "Get", &name, Call::ListItems)
    }

    fn returned(&mut self, call: Call, reply: &Message) -> Result<(), AnyError> {
        let failed = reply.kind == dbus::ERROR;
        match call {
            Call::RequestName => {
                self.watching = reply.body::<(u32,)>()?.0 == NAME_ACQUIRED;
                if self.watching {
                    return Ok(());
                }
                self.follow_watcher()
            }
            Call::ListItems => {
                for name in <Vec<String>>::try_from(reply.body::<(OwnedValue,)>()?.0)? {
                    self.add_item(item_key(&name, &reply.sender))?;
                }
                Ok(())
            }
            Call::ItemOwner(key) if failed => {
                self.registered.retain(|other| *other != key);
                Ok(())
            }
            Call::ItemOwner(key) => {
                let (owner,) = reply.body::<(String,)>()?;
                self.items.insert(key.clone(), Item::new(owner.clone()));
                self.find_session(&owner, Question::ShowItem(key))
            }
            Call::Process(question) => {
                let pid = if failed { 0 } else { reply.body::<(u32,)>()?.0 };
                self.ask(&format!("session {pid}\n"), Request::Session(question))
            }
            Call::Properties(key) if failed => {
                self.remove_item(&key);
                Ok(())
            }
            Call::Properties(key) => self.loaded(key, reply.body::<(Properties,)>()?.0),
            // Some programs only have a menu and nothing to open a window with.
            Call::Activate(key) if failed => self.open_menu(key),
            Call::Activate(key) => {
                let names = self.items.get(&key).map(|item| item.names.clone()).unwrap_or_default();
                ui::bring_program_to_front(names);
                Ok(())
            }
            Call::PrepareMenu(key) => {
                let Some(menu) = self.menu_of(&key) else { return Ok(()) };
                let target = Target { service: service_of(&key), path: &menu, interface: MENU };
                let everything = (0i32, -1i32, Vec::<String>::new());
                self.call(&target, "GetLayout", &everything, Call::Menu(key.clone()))
            }
            Call::Menu(_) if failed => Ok(()),
            Call::Menu(key) => {
                type Node = (i32, Properties, Vec<OwnedValue>);
                let (_, (_, _, children)) = reply.body::<(u32, Node)>()?;
                ui::show_menu(key, children.iter().filter_map(|child| menu_entry(child)).collect());
                Ok(())
            }
        }
    }

    fn answered(&mut self, line: String) -> Result<(), AnyError> {
        self.requests.pop_front().map_or(Ok(()), |request| self.resolve(request, line))
    }

    fn resolve(&mut self, request: Request, answer: String) -> Result<(), AnyError> {
        match request {
            Request::Session(Question::HasTray(call)) => self.describe(&call, !answer.is_empty()),
            Request::Session(Question::ShowItem(key)) if answer == self.session => self.load(key),
            Request::Session(Question::ShowItem(key)) => {
                self.items.remove(&key);
                Ok(())
            }
            Request::Icon(key) => {
                self.show(&key, (!answer.is_empty()).then_some(Icon::File(answer)));
                self.finish_loading(key)
            }
        }
    }

    // ---- Icons ----

    fn add_item(&mut self, key: Key) -> Result<(), AnyError> {
        if !self.registered.contains(&key) {
            self.registered.push(key.clone());
        }
        if self.items.contains_key(&key) {
            return self.load(key);
        }
        self.call(&BUS, "GetNameOwner", &(service_of(&key).to_owned(),), Call::ItemOwner(key))
    }

    fn find_session(&mut self, owner: &str, question: Question) -> Result<(), AnyError> {
        self.call(&BUS, "GetConnectionUnixProcessID", &(owner,), Call::Process(question))
    }

    fn load(&mut self, key: Key) -> Result<(), AnyError> {
        let Some(item) = self.items.get_mut(&key) else { return Ok(()) };
        if item.loading {
            item.stale = true;
            return Ok(());
        }
        item.loading = true;
        let target = Target { service: service_of(&key), path: path_of(&key), interface: PROPERTIES };
        self.call(&target, "GetAll", &(ITEM,), Call::Properties(key.clone()))
    }

    fn loaded(&mut self, key: Key, properties: Properties) -> Result<(), AnyError> {
        let Some(item) = self.items.get_mut(&key) else { return Ok(()) };
        item.names = vec![tooltip(&properties), text(&properties, "Title"), text(&properties, "Id")];
        item.names.retain(|name| !name.is_empty());
        item.menu = Some(text(&properties, "Menu")).filter(|path| path.len() > 1);
        item.only_menu = flag(&properties, "ItemIsMenu", false);

        let status = text(&properties, "Status");
        if status == "Passive" {
            ui::remove(key.clone());
            return self.finish_loading(key);
        }
        let kinds: &[&str] = if status == "NeedsAttention" { &["Attention", ""] } else { &[""] };
        let icon = kinds.iter().find_map(|kind| pixels(&properties, &format!("{kind}IconPixmap")));
        if icon.is_some() {
            self.show(&key, icon);
            return self.finish_loading(key);
        }
        let mut names = kinds.iter().map(|kind| text(&properties, &format!("{kind}IconName")));
        let name = names.find(|name| !name.is_empty()).unwrap_or_default();
        let dir = text(&properties, "IconThemePath");
        // Each question is one line, with the name and directory separated by a space.
        let valid = !name.contains(char::is_whitespace) && !dir.contains(char::is_control);
        let line = if valid { format!("icon {name} {dir}\n") } else { "icon  \n".into() };
        self.ask(&line, Request::Icon(key))
    }

    fn finish_loading(&mut self, key: Key) -> Result<(), AnyError> {
        let Some(item) = self.items.get_mut(&key) else { return Ok(()) };
        item.loading = false;
        if std::mem::take(&mut item.stale) {
            return self.load(key);
        }
        Ok(())
    }

    fn show(&self, key: &Key, icon: Option<Icon>) {
        if let Some(item) = self.items.get(key) {
            ui::show(key.clone(), item.name(), icon);
            let _ = self.shown.send(());
        }
    }

    fn remove_item(&mut self, key: &Key) {
        if self.items.remove(key).is_some() {
            ui::remove(key.clone());
        }
    }

    /// `name` left the bus, so remove the icons it registered.
    fn remove_items(&mut self, name: &str) -> Result<(), AnyError> {
        let gone = |key: &Key, item: Option<&Item>| {
            service_of(key) == name || item.is_some_and(|item| item.owner == name)
        };
        let (removed, kept) =
            std::mem::take(&mut self.registered).into_iter().partition(|key| gone(key, self.items.get(key)));
        self.registered = kept;
        for key in removed.into_iter().filter(|_| self.watching) {
            self.announce("StatusNotifierItemUnregistered", &key)?;
        }
        let removed: Vec<_> = self
            .items
            .iter()
            .filter(|(key, item)| gone(key, Some(item)))
            .map(|(key, _)| key.clone())
            .collect();
        removed.iter().for_each(|key| self.remove_item(key));
        Ok(())
    }

    // ---- Clicks and menus ----

    fn click(&mut self, key: Key, wants_menu: bool) -> Result<(), AnyError> {
        let Some(item) = self.items.get(&key) else { return Ok(()) };
        if wants_menu || item.only_menu {
            return self.open_menu(key);
        }
        let target = Target { service: service_of(&key), path: path_of(&key), interface: ITEM };
        self.call(&target, "Activate", &(0i32, 0i32), Call::Activate(key.clone()))
    }

    fn open_menu(&mut self, key: Key) -> Result<(), AnyError> {
        let Some(menu) = self.menu_of(&key) else {
            // The program draws the menu itself.
            let target = Target { service: service_of(&key), path: path_of(&key), interface: ITEM };
            self.bus.call(&target, "ContextMenu", &(0i32, 0i32))?;
            return Ok(());
        };
        // Let the program update the menu's content first.
        let target = Target { service: service_of(&key), path: &menu, interface: MENU };
        self.call(&target, "AboutToShow", &(0i32,), Call::PrepareMenu(key.clone()))
    }

    fn pick(&mut self, key: &Key, id: i32) -> Result<(), AnyError> {
        let Some(menu) = self.menu_of(key) else { return Ok(()) };
        let target = Target { service: service_of(key), path: &menu, interface: MENU };
        self.bus.call(&target, "Event", &(id, "clicked", Value::from(0i32), 0u32))?;
        Ok(())
    }

    fn menu_of(&self, key: &Key) -> Option<String> {
        self.items.get(key)?.menu.clone()
    }
}

/// Programs may register with a bus name, an object path, or both joined together.
fn item_key(name: &str, sender: &str) -> Key {
    if name.starts_with('/') {
        format!("{sender}{name}")
    } else if name.contains('/') {
        name.to_owned()
    } else {
        format!("{name}{DEFAULT_ITEM_PATH}")
    }
}

fn service_of(key: &str) -> &str {
    key.find('/').map_or(key, |at| &key[..at])
}

fn path_of(key: &str) -> &str {
    key.find('/').map_or(DEFAULT_ITEM_PATH, |at| &key[at..])
}

fn text(properties: &Properties, name: &str) -> String {
    match properties.get(name).map(|value| &**value) {
        Some(Value::Str(text)) => text.to_string(),
        Some(Value::ObjectPath(path)) => path.to_string(),
        _ => String::new(),
    }
}

fn tooltip(properties: &Properties) -> String {
    match properties.get("ToolTip").map(|value| &**value) {
        // Icon name, icon, title, text
        Some(Value::Structure(parts)) => match parts.fields() {
            [_, _, Value::Str(title), _] => title.to_string(),
            _ => String::new(),
        },
        _ => String::new(),
    }
}

fn flag(properties: &Properties, name: &str, default: bool) -> bool {
    match properties.get(name).map(|value| &**value) {
        Some(Value::Bool(flag)) => *flag,
        _ => default,
    }
}

/// Programs offer several sizes. Take the smallest that is large enough: menu bar icons are 18
/// points high, or 36 pixels on Retina.
fn pixels(properties: &Properties, name: &str) -> Option<Icon> {
    const WANTED: i32 = 36;
    let sizes: Vec<(i32, i32, Vec<u8>)> = properties.get(name)?.try_clone().ok()?.try_into().ok()?;
    let usable = sizes.into_iter().filter(|(width, height, argb)| {
        (1..=1024).contains(width)
            && (1..=1024).contains(height)
            && argb.len() == *width as usize * *height as usize * 4
    });
    let (width, height, mut pixels) =
        usable.min_by_key(|(width, _, _)| if *width >= WANTED { *width } else { i32::MAX - width })?;
    // Network byte order ARGB to RGBA
    pixels.as_chunks_mut::<4>().0.iter_mut().for_each(|pixel| pixel.rotate_left(1));
    Some(Icon::Pixels(width as usize, height as usize, pixels))
}

/// Returns `None` for hidden menu items.
fn menu_entry(node: &Value) -> Option<MenuEntry> {
    let Value::Structure(node) = node else { return None };
    let [Value::I32(id), Value::Dict(properties), Value::Array(children)] = node.fields() else {
        return None;
    };
    let properties: Properties = properties.try_clone().ok()?.try_into().ok()?;
    if !flag(&properties, "visible", true) {
        return None;
    }
    let children = children.iter().filter_map(|child| match child {
        Value::Value(child) => menu_entry(child),
        child => menu_entry(child),
    });
    let separator = text(&properties, "type") == "separator";
    Some(MenuEntry {
        id: *id,
        label: (!separator).then(|| without_mnemonic(&text(&properties, "label"))),
        enabled: flag(&properties, "enabled", true),
        checked: matches!(properties.get("toggle-state").map(|value| &**value), Some(Value::I32(1))),
        children: children.collect(),
    })
}

/// `_` marks the shortcut letter, which the Mac does not use; two in a row stand for an underscore.
/// Chinese menus put the letter in parentheses at the end, which are removed entirely.
fn without_mnemonic(label: &str) -> String {
    let label = match label.rsplit_once("(_") {
        Some((name, letter)) if letter.ends_with(')') && letter.chars().count() == 2 => name.trim_end(),
        _ => label,
    };
    label.replace("__", "\0").replace('_', "").replace('\0', "_")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn properties(values: Vec<(&str, Value)>) -> Properties {
        values.into_iter().map(|(name, value)| (name.to_owned(), value.try_into().unwrap())).collect()
    }

    #[test]
    fn items_are_named_by_service_and_path() {
        for (name, key) in [
            ("org.kde.StatusNotifierItem-7-1", "org.kde.StatusNotifierItem-7-1/StatusNotifierItem"),
            ("/org/ayatana/Item", ":1.5/org/ayatana/Item"),
            (":1.9/Item", ":1.9/Item"),
        ] {
            assert_eq!(item_key(name, ":1.5"), key);
        }
        assert_eq!((service_of(":1.9/a/b"), path_of(":1.9/a/b")), (":1.9", "/a/b"));
    }

    #[test]
    fn smallest_sufficient_icon_is_used() {
        let icon = |sizes: &[i32]| {
            let sizes: Vec<_> = sizes
                .iter()
                .map(|size| (*size, *size, [1u8, 2, 3, 4].repeat((size * size) as usize)))
                .collect();
            pixels(&properties(vec![("IconPixmap", sizes.into())]), "IconPixmap")
        };
        for (sizes, wanted) in [(&[16, 64, 48, 22][..], 48), (&[16, 22], 22)] {
            let Some(Icon::Pixels(width, height, rgba)) = icon(sizes) else { panic!("no icon") };
            assert_eq!((width, height, &rgba[..4]), (wanted, wanted, &[2, 3, 4, 1][..]));
        }
        assert_eq!(icon(&[]), None);
    }

    #[test]
    fn broken_icons_are_ignored() {
        let broken = vec![(40i32, 40i32, vec![0u8; 7]), (-1, 1, vec![])];
        assert_eq!(pixels(&properties(vec![("IconPixmap", broken.into())]), "IconPixmap"), None);
    }

    #[test]
    fn menu_is_parsed() {
        let node = |id: i32, values: Vec<(&str, Value<'static>)>, children: Vec<Value<'static>>| {
            let values: HashMap<String, Value> =
                values.into_iter().map(|(name, value)| (name.to_owned(), value)).collect();
            Value::from((id, values, children))
        };
        let hidden = node(3, vec![("visible", false.into())], vec![]);
        let quit = node(2, vec![("label", "_Quit a__b".into()), ("enabled", false.into())], vec![]);
        let line = node(4, vec![("type", "separator".into())], vec![]);
        let root =
            node(1, vec![("label", "More".into()), ("toggle-state", 1i32.into())], vec![quit, hidden, line]);
        let entry = menu_entry(&root).unwrap();
        assert_eq!((entry.id, entry.label.as_deref(), entry.checked), (1, Some("More"), true));
        let [quit, line] = &entry.children[..] else { panic!("{:?}", entry.children) };
        assert_eq!((quit.label.as_deref(), quit.enabled), (Some("Quit a_b"), false));
        assert_eq!(line.label, None);
    }

    #[test]
    fn shortcut_letters_are_dropped() {
        for (label, shown) in [("_Quit", "Quit"), ("退出(_Q)", "退出"), ("a__b", "a_b"), ("f(_xy)", "f(xy)")]
        {
            assert_eq!(without_mnemonic(label), shown);
        }
    }

    #[test]
    fn hidden_icon_comes_back() {
        let (bus, _remote) = UnixStream::pair().unwrap();
        let (script, answers) = UnixStream::pair().unwrap();
        answers.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
        let mut asked = BufReader::new(answers).lines();
        let mut tray = Tray::new(Client::new(bus), Some(script), "x".into(), mpsc::channel().0);
        let key = ":1.5/StatusNotifierItem".to_owned();
        tray.items.insert(key.clone(), Item::new(":1.5".into()));

        for status in ["Active", "Passive", "Active"] {
            tray.load(key.clone()).unwrap();
            let values = vec![("Status", status.into()), ("IconName", "firefox".into())];
            tray.loaded(key.clone(), properties(values)).unwrap();
            if status == "Active" {
                assert_eq!(asked.next().unwrap().unwrap(), "icon firefox ");
                // Something changed before the icon arrived: wait, then fetch once more.
                let calls = tray.calls.len();
                tray.load(key.clone()).unwrap();
                assert_eq!(tray.calls.len(), calls);
                tray.answered(String::new()).unwrap();
                assert_eq!(tray.calls.len(), calls + 1);
                tray.items.get_mut(&key).unwrap().loading = false;
            }
        }
    }

    #[test]
    fn without_ssh_every_program_is_ours() {
        let (bus, _remote) = UnixStream::pair().unwrap();
        let mut tray = Tray::new(Client::new(bus), None, "x".into(), mpsc::channel().0);
        let key = ":1.5/StatusNotifierItem".to_owned();
        tray.items.insert(key.clone(), Item::new(":1.5".into()));
        tray.ask("session 7\n", Request::Session(Question::ShowItem(key.clone()))).unwrap();
        assert!(matches!(tray.calls.values().next(), Some(Call::Properties(_))));

        // Programs that only give an icon name are shown properly too, without waiting forever.
        tray.loaded(key.clone(), properties(vec![("IconName", "firefox".into())])).unwrap();
        assert!(!tray.items[&key].loading && tray.requests.is_empty());
    }
}
