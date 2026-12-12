//! 把远端程序的托盘图标放进 Mac 菜单栏。
//!
//! Linux 程序在会话总线上找「托盘管理者」（StatusNotifierWatcher）登记图标。每次连接都有一个单独的进程
//! （多路复用时是共用的后台进程，见 `shared.rs`），经 ssh 连上远端的总线来当管理者；
//! 已经有别人在当时，就只从它那里读取。
//!
//! 不经 ssh 时，远端的服务端把程序专用的总线转发过来，上面都是自己的程序，也没有脚本可问。
//!
//! 经 ssh 时，远端自己的桌面用的是同一条总线，所以只显示由本次连接启动的程序，靠环境变量 `MAYPIPE_SESSION` 辨认。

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

use objc2::MainThreadMarker;
use zvariant::{ObjectPath, OwnedValue, Value};

use crate::{
    app_info, args,
    dbus::{self, AnyError, Client, Message, Target, BUS},
    display, shared, tray_ui,
};

/// 主进程以此为第一个参数启动托盘进程，后面是会话目录和 ssh 参数。
pub const SUBCOMMAND: &str = "__tray";

const WATCHER: Target = Target {
    service: "org.kde.StatusNotifierWatcher",
    path: "/StatusNotifierWatcher",
    interface: "org.kde.StatusNotifierWatcher",
};
const ITEM: &str = "org.kde.StatusNotifierItem";
const DEFAULT_ITEM_PATH: &str = "/StatusNotifierItem";
const MENU: &str = "com.canonical.dbusmenu";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
/// 允许桌面自己的托盘启动后接手，不和它抢。
const ALLOW_REPLACEMENT: u32 = 1;
const NAME_ACQUIRED: u32 = 1;

type Properties = HashMap<String, OwnedValue>;

/// 图标的身份：总线名称加对象路径，如 `:1.5/StatusNotifierItem`。
pub type Key = String;

#[derive(Debug, Clone, PartialEq)]
pub enum Icon {
    /// 宽、高和 RGBA 像素
    Pixels(usize, usize, Vec<u8>),
    /// 图标文件的内容，base64 编码
    File(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct MenuEntry {
    pub id: i32,
    /// 分隔线没有文字
    pub label: Option<String>,
    pub enabled: bool,
    pub checked: bool,
    pub children: Vec<MenuEntry>,
}

pub enum Event {
    Bus(Message),
    /// 远端脚本的一行回答，见 `remote_tray.sh`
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

/// 等待总线回答的调用。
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

/// 查程序是从哪里启动的，为了什么。
enum Question {
    ShowItem(Key),
    /// 程序来问有没有托盘可用
    HasTray(Message),
}

/// 等待远端脚本回答的提问。
enum Request {
    Session(Question),
    Icon(Key),
}

struct Item {
    /// 信号里只有这个名称
    owner: String,
    /// 程序给自己的各种名称，第一个用来显示
    names: Vec<String>,
    menu: Option<String>,
    only_menu: bool,
    /// 正在取属性或图标文件。一次只取一遍，免得迟到的回答盖掉新的
    loading: bool,
    /// 取的时候又有变化，取完要再取一遍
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
    /// 运行着 `remote_tray.sh`，不经 ssh 时没有
    script: Option<UnixStream>,
    session: String,
    /// 有图标要显示了，通知主线程启动 AppKit
    shown: Sender<()>,
    /// 自己在总线上的名称
    name: String,
    calls: HashMap<u32, Call>,
    requests: VecDeque<Request>,
    /// 自己是不是管理者
    watching: bool,
    /// 所有登记过的图标，包括别处启动的程序的。接手当管理者时，有的程序不会重新登记，所以一直留着
    registered: Vec<Key>,
    other_hosts: HashSet<String>,
    items: HashMap<Key, Item>,
}

/// 启动托盘进程。没有程序使用托盘时，它只是在后台等着。
/// 不经 ssh 时 `ssh` 为空，`bus` 是接到总线的 socket。
pub fn spawn(session_dir: &Path, ssh: &[OsString], bus: Option<UnixStream>) -> io::Result<Child> {
    Command::new(std::env::current_exe()?)
        .arg(SUBCOMMAND)
        .arg(session_dir)
        .args(ssh)
        .stdin(bus.map_or_else(Stdio::null, |bus| OwnedFd::from(bus).into()))
        .stdout(Stdio::null())
        .spawn()
}

/// 不经 ssh 时，远端每转发来一条总线连接，就启动一个托盘进程。
///
/// 远端的服务端只向总线请求认证，总线的回答和之后的消息都原样转发。
/// 必须由远端先发数据：隧道收到第一段数据才会建立连接。
pub fn accept_buses(listener: UnixListener, session_dir: &Path) {
    for stream in listener.incoming() {
        match stream.and_then(|stream| spawn(session_dir, &[], Some(stream))) {
            Ok(mut child) => drop(std::thread::spawn(move || child.wait())),
            Err(err) => tracing::error!("启动托盘进程失败: {err}"),
        }
    }
}

/// 托盘进程的入口。
pub fn run(args: Vec<OsString>) -> Result<Infallible, AnyError> {
    let mtm = MainThreadMarker::new().expect("main 在主线程上运行");
    let [session_dir, ssh @ ..] = &args[..] else { return Err("缺少会话目录".into()) };
    std::thread::spawn(display::exit_with_parent);

    let (events, inbox) = mpsc::channel();
    let (shown, first_item) = mpsc::channel();
    let tray = match Tray::connect(Path::new(session_dir), ssh, &events, shown) {
        Ok(tray) => tray,
        Err(err) => {
            // 没有 systemd、没有会话总线或要输密码的主机，不显示托盘就是了。
            tracing::error!("连不上远端的会话总线，不显示托盘图标: {err}");
            std::process::exit(0);
        }
    };
    std::thread::spawn(move || {
        tray.run(&inbox);
        std::process::exit(0);
    });
    // 有图标要显示了才启动 AppKit。
    let _ = first_item.recv();
    tray_ui::run(mtm, events, session_dir.into())
}

/// 多路复用时由后台进程负责托盘，另外一直显示一个 maypipe 自己的图标。
pub fn run_shared(session_dir: PathBuf, address: &str, ssh: &[OsString]) -> Result<Infallible, AnyError> {
    let mtm = MainThreadMarker::new().expect("main 在主线程上运行");
    let (events, inbox) = mpsc::channel();
    let (dir, ssh, sender) = (session_dir.clone(), ssh.to_vec(), events.clone());
    std::thread::spawn(move || {
        match Tray::connect(&dir, &ssh, &sender, mpsc::channel().0) {
            Ok(tray) => tray.run(&inbox),
            Err(err) => tracing::debug!("连不上远端的会话总线，不显示程序的托盘图标: {err}"),
        }
        // 没有托盘也能共用连接。
        shared::wait_until_disconnected();
        std::process::exit(0);
    });
    tray_ui::show_connection(address);
    tray_ui::run(mtm, events, session_dir)
}

fn start_bus(ssh: &[OsString], events: Sender<Event>) -> Result<Client, AnyError> {
    let stream = if ssh.is_empty() {
        // 由远端的服务端请求认证，见 `accept_buses`。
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
        // 远端的 shell 启动文件可能先打印别的内容。
        for line in lines.skip_while(|line| line != READY).skip(1) {
            let _ = events.send(Event::Answer(line));
        }
        let _ = events.send(Event::Disconnected);
    });
    Ok(stream)
}

/// 在远端运行命令，返回接着它的输入和输出的 socket。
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
        let session = session_dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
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

    /// 处理各种事件，直到连接断开。
    fn run(mut self, inbox: &Receiver<Event>) {
        if let Err(err) = self.watch() {
            tracing::debug!("当不了托盘管理者: {err}");
            return;
        }
        for event in inbox {
            // 一条消息处理不了，不影响其他图标；连接断了会另外收到通知。
            let result = match event {
                Event::Bus(message) => self.receive(message),
                Event::Answer(line) => self.answered(line),
                Event::Click { key, wants_menu } => self.click(key, wants_menu),
                Event::Pick { key, id } => self.pick(&key, id),
                Event::Disconnected => break,
            };
            if let Err(err) = result {
                tracing::debug!("托盘消息处理失败: {err}");
            }
        }
        self.items.keys().for_each(|key| tray_ui::remove(key.clone()));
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
            // 总线上都是自己的程序，图标文件则无从去找。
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
            self.name.clone_from(&message.destination); // 总线的第一条回答就是发给自己的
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

    // ---- 当管理者 ----

    /// 程序来登记图标，或询问托盘的情况。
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

    /// `has_tray`：登记之后有没有地方显示。程序据此决定关窗口时是退出还是藏进托盘。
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

    // ---- 收到信号和回答 ----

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

    /// 别人是管理者，从它那里读取图标。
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
            // 有的程序只有菜单，没有「打开窗口」。
            Call::Activate(key) if failed => self.open_menu(key),
            Call::Activate(key) => {
                let names = self.items.get(&key).map(|item| item.names.clone()).unwrap_or_default();
                tray_ui::bring_program_to_front(names);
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
                tray_ui::show_menu(key, children.iter().filter_map(|child| menu_entry(child)).collect());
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

    // ---- 图标 ----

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
            tray_ui::remove(key.clone());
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
        // 每次提问占一行，名称和目录以空格隔开。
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
            tray_ui::show(key.clone(), item.name(), icon);
            let _ = self.shown.send(());
        }
    }

    fn remove_item(&mut self, key: &Key) {
        if self.items.remove(key).is_some() {
            tray_ui::remove(key.clone());
        }
    }

    /// 总线上的 `name` 不在了，它登记的图标也去掉。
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

    // ---- 点击和菜单 ----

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
            // 菜单由程序自己画。
            let target = Target { service: service_of(&key), path: path_of(&key), interface: ITEM };
            self.bus.call(&target, "ContextMenu", &(0i32, 0i32))?;
            return Ok(());
        };
        // 先让程序更新菜单的内容。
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

/// 程序登记时给的可能是总线名称、对象路径，或者两者连着。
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
        // 图标名称、图标、标题、正文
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

/// 程序会给出几种大小，取刚好够用的：菜单栏图标高 18 个点，Retina 屏上是 36 像素。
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
    // 网络字节序的 ARGB 转成 RGBA
    pixels.chunks_exact_mut(4).for_each(|pixel| pixel.rotate_left(1));
    Some(Icon::Pixels(width as usize, height as usize, pixels))
}

/// 隐藏的菜单项返回 `None`。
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

/// `_` 标出快捷字母，Mac 不用；两个连写才是下划线本身。中文菜单把字母写在末尾的括号里，整个去掉。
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
            let Some(Icon::Pixels(width, height, rgba)) = icon(sizes) else { panic!("没有图标") };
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
                // 图标还没取回来时又有变化：先等着，取完再取一遍。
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

        // 只给图标名称的程序也能显示完，不会一直等着。
        tray.loaded(key.clone(), properties(vec![("IconName", "firefox".into())])).unwrap();
        assert!(!tray.items[&key].loading && tray.requests.is_empty());
    }

    #[test]
    fn remote_script_can_be_quoted() {
        assert!(!include_str!("remote_tray.sh").contains('\''));
    }
}
