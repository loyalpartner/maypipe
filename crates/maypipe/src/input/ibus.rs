//! 冒充远端的 IBus 输入法，让 X11 程序也能用 Mac 输入法。
//!
//! X11 程序没有 Wayland 的输入法协议，较老的 Qt 在 Wayland 下也可能不用它。
//! 但 GTK、Qt 都带 IBus 客户端，且能用环境变量指定地址。
//! 主进程在本地监听，ssh 把远端的 socket 转发过来（见 `args.rs`），程序就把这里当成 ibus-daemon。
//!
//! 一条 IBus 连接属于哪个显示进程无从得知，所以把输入框的状态告诉所有显示进程，
//! 有键盘焦点的那个把输入法的结果发回来。

use std::{
    collections::HashMap,
    io::{self, BufRead, BufReader, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use zvariant::{ObjectPath, OwnedValue, Value};

use crate::{
    dbus::{authenticate, read_message, AnyError, Client, Message, METHOD_CALL},
    input::text_input::Composition,
};

/// 程序正在接收文字的输入框。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Input {
    /// 光标的位置（像素），从窗口左上角算起：x、y、宽、高。程序还没说时为空。
    pub cursor: Option<(i32, i32, i32, i32)>,
}

const SERVICE: &str = "org.freedesktop.IBus";
const INPUT_CONTEXT: &str = "org.freedesktop.IBus.InputContext";
const CONTEXT_PATH: &str = "/org/freedesktop/IBus/InputContext_";

/// 主进程里的 IBus 服务。
#[derive(Clone, Default)]
pub struct Server(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
    /// 到各显示进程的连接
    displays: Vec<UnixStream>,
    last_context: u32,
    contexts: HashMap<u32, InputContext>,
    focused: Option<u32>,
}

struct InputContext {
    client: Arc<Client>,
    input: Input,
    password: bool,
    /// 程序要求用带模式的拼写信号；只认其中一种，发错就不显示。
    preedit_mode: bool,
}

impl State {
    /// 正在接收文字的输入框。密码框不经过输入法。
    fn active(&self) -> Option<(u32, &InputContext)> {
        let id = self.focused?;
        self.contexts.get(&id).filter(|c| !c.password).map(|c| (id, c))
    }

    fn input(&self) -> Option<Input> {
        self.active().map(|(_, c)| c.input.clone())
    }

    fn add_context(&mut self, client: Arc<Client>) -> u32 {
        self.last_context += 1;
        let input = Input { cursor: None };
        let context = InputContext { client, input, password: false, preedit_mode: false };
        self.contexts.insert(self.last_context, context);
        self.last_context
    }

    /// 修改输入框，状态变了才通知显示进程。
    fn update(&mut self, change: impl FnOnce(&mut Self)) {
        let before = self.input();
        change(self);
        let input = self.input();
        if input != before {
            self.displays.retain_mut(|display| send_line(display, &input).is_ok());
        }
    }
}

impl Server {
    /// 在 `path` 上等程序来连。
    pub fn start(path: &Path) -> io::Result<Self> {
        let server = Self::default();
        let listener = UnixListener::bind(path)?;
        let this = server.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let this = this.clone();
                std::thread::spawn(move || {
                    if let Err(err) = this.serve(stream) {
                        tracing::warn!("IBus 连接出错: {err}");
                    }
                });
            }
        });
        Ok(server)
    }

    /// 返回给一个显示进程用的连接：它从中读到 [`Input`]，写回 [`Composition`]。
    pub fn connect_display(&self) -> io::Result<UnixStream> {
        let (mut ours, theirs) = UnixStream::pair()?;
        let reader = ours.try_clone()?;
        {
            let mut state = self.state();
            send_line(&mut ours, &state.input())?;
            state.displays.push(ours);
        }
        let this = self.clone();
        read_lines(reader, move |composition| this.compose(&composition));
        Ok(theirs)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn compose(&self, composition: &Composition) {
        let state = self.state();
        let Some((id, context)) = state.active() else { return };
        if let Err(err) = context.compose(id, composition) {
            tracing::debug!("发送文字失败: {err}"); // 程序刚退出，连接线程会清理
        }
    }

    fn serve(&self, stream: UnixStream) -> Result<(), AnyError> {
        let client = Arc::new(Client::new(stream.try_clone()?));
        let mut reader = BufReader::new(stream);
        let result = authenticate(&mut reader, &client).and_then(|()| {
            while let Some(call) = read_message(&mut reader)? {
                if call.kind == METHOD_CALL {
                    self.handle(&client, &call)?;
                }
            }
            Ok(())
        });
        self.state().update(|s| s.contexts.retain(|_, c| !Arc::ptr_eq(&c.client, &client)));
        result
    }

    fn handle(&self, client: &Arc<Client>, call: &Message) -> Result<(), AnyError> {
        tracing::debug!("IBus {} {}", call.path, call.member);
        if let Some(id) = call.path.strip_prefix(CONTEXT_PATH).and_then(|id| id.parse().ok()) {
            return self.handle_context(client, call, id);
        }
        match call.member.as_str() {
            "Hello" => client.reply(call, &":1.1"),
            "RequestName" => client.reply(call, &1u32),
            "GetNameOwner" => client.reply(call, &SERVICE),
            "NameHasOwner" => client.reply(call, &true),
            "AddMatch" | "RemoveMatch" => client.reply(call, &()),
            "CreateInputContext" => {
                let id = self.state().add_context(client.clone());
                client.reply(call, &context_path(id)?)
            }
            _ => client.reply_unknown(call),
        }
    }

    fn handle_context(&self, client: &Arc<Client>, call: &Message, id: u32) -> Result<(), AnyError> {
        // 只能操作自己建的输入框。
        if !self.state().contexts.get(&id).is_some_and(|c| Arc::ptr_eq(&c.client, client)) {
            return client.reply_unknown(call);
        }
        let update = |change: &dyn Fn(&mut InputContext)| {
            self.state().update(|s| {
                if let Some(context) = s.contexts.get_mut(&id) {
                    change(context);
                }
            });
        };
        match call.member.as_str() {
            // 该由输入法处理的按键，在 Mac 这边就已经拦下了。
            "ProcessKeyEvent" => return client.reply(call, &false),
            "GetAll" => return client.reply(call, &HashMap::<&str, Value>::new()),
            "FocusIn" => self.state().update(|s| s.focused = Some(id)),
            "FocusOut" => self.state().update(|s| s.focused = s.focused.filter(|&f| f != id)),
            "Destroy" => self.state().update(|s| drop(s.contexts.remove(&id))),
            // 前者相对 X11 屏幕；后者相对窗口，较老的 Qt 在 Wayland 下也用 IBus 时走这个。
            "SetCursorLocation" | "SetCursorLocationRelative" => {
                let cursor = call.body()?;
                update(&|c| c.input.cursor = Some(cursor));
            }
            "Set" => {
                let (_, name, value): (String, String, OwnedValue) = call.body()?;
                match (name.as_str(), &*value) {
                    ("ClientCommitPreedit", Value::Structure(s)) => {
                        let on = matches!(s.fields(), [Value::Bool(true)]);
                        update(&|c| c.preedit_mode = on);
                    }
                    ("ContentType", Value::Structure(s)) => {
                        // IBUS_INPUT_PURPOSE_PASSWORD 和 PIN
                        let password = matches!(s.fields(), [Value::U32(8 | 9), _]);
                        update(&|c| c.password = password);
                    }
                    _ => {}
                }
            }
            "SetCapabilities" | "SetSurroundingText" | "Reset" | "Enable" | "Disable" | "SetEngine"
            | "PropertyActivate" => {}
            _ => return client.reply_unknown(call),
        }
        client.reply(call, &())
    }
}

impl InputContext {
    fn compose(&self, id: u32, composition: &Composition) -> Result<(), AnyError> {
        let Composition { commit, preedit, cursor } = composition;
        let path = context_path(id)?;
        if !commit.is_empty() {
            // 先清掉拼写内容，否则有的程序会把两者都留下。
            self.send_preedit(&path, "", 0)?;
            let body = (ibus_text(commit, false),);
            self.client.signal(Some(SERVICE), &path, INPUT_CONTEXT, "CommitText", &body)?;
        }
        if commit.is_empty() || !preedit.is_empty() {
            self.send_preedit(&path, preedit, cursor.1)?;
        }
        Ok(())
    }

    /// `cursor` 是字节位置，IBus 要的是第几个字符。
    fn send_preedit(&self, path: &ObjectPath, text: &str, cursor: usize) -> Result<(), AnyError> {
        let cursor = text.get(..cursor).map_or(0, |before| before.chars().count() as u32);
        let (text, visible) = (ibus_text(text, true), !text.is_empty());
        if self.preedit_mode {
            // 0：失去焦点时丢弃没拼完的内容，Mac 这边也是丢弃。
            let body = (text, cursor, visible, 0u32);
            self.client.signal(Some(SERVICE), path, INPUT_CONTEXT, "UpdatePreeditTextWithMode", &body)
        } else {
            let body = (text, cursor, visible);
            self.client.signal(Some(SERVICE), path, INPUT_CONTEXT, "UpdatePreeditText", &body)
        }
    }
}

fn context_path(id: u32) -> Result<ObjectPath<'static>, zvariant::Error> {
    ObjectPath::try_from(format!("{CONTEXT_PATH}{id}"))
}

/// IBus 把文字包成 `(类型名, 附件, 文字, 样式表)`。
fn ibus_text(text: &str, underline: bool) -> Value<'static> {
    const TYPE_UNDERLINE: u32 = 1;
    const UNDERLINE_SINGLE: u32 = 1;
    let no_attachments = HashMap::<String, Value>::new;
    let mut styles: Vec<Value> = Vec::new();
    if underline && !text.is_empty() {
        let (start, end) = (0u32, text.chars().count() as u32);
        let name = "IBusAttribute".to_owned();
        styles.push(Value::new((name, no_attachments(), TYPE_UNDERLINE, UNDERLINE_SINGLE, start, end)));
    }
    let styles = Value::new(("IBusAttrList".to_owned(), no_attachments(), styles));
    Value::new(("IBusText".to_owned(), no_attachments(), text.to_owned(), styles))
}

// ---- 主进程和显示进程之间，每行一个 JSON ----

pub fn send_line(stream: &mut UnixStream, value: &impl Serialize) -> io::Result<()> {
    let mut line = serde_json::to_vec(value)?;
    line.push(b'\n');
    stream.write_all(&line)
}

/// 在后台线程逐行读取，直到对方退出。
pub fn read_lines<T: DeserializeOwned>(stream: UnixStream, handle: impl Fn(T) + Send + 'static) {
    std::thread::spawn(move || {
        for line in BufReader::new(stream).lines().map_while(Result::ok) {
            match serde_json::from_str(&line) {
                Ok(value) => handle(value),
                Err(err) => tracing::warn!("内部消息无法识别: {err}"),
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use zvariant::DynamicType;

    use super::*;
    use crate::dbus::{encode_call, ERROR, SIGNAL};

    /// 用真实的客户端消息格式走一遍：登录、建输入框、输入文字。
    struct Program {
        stream: UnixStream,
        serial: u32,
    }

    impl Program {
        fn connect(server: &Server) -> Self {
            let (mut stream, theirs) = UnixStream::pair().unwrap();
            let server = server.clone();
            std::thread::spawn(move || server.serve(theirs).unwrap());
            stream.write_all(b"\0AUTH EXTERNAL 31303030\r\nNEGOTIATE_UNIX_FD\r\nBEGIN\r\n").unwrap();
            let mut answer = [0; 37 + 7];
            stream.read_exact(&mut answer).unwrap();
            assert!(answer.starts_with(b"OK ") && answer.ends_with(b"\r\nERROR\r\n"));
            Self { stream, serial: 0 }
        }

        fn call<B: Serialize + DynamicType>(&mut self, path: &str, member: &str, body: &B) -> Message {
            self.serial += 1;
            self.stream.write_all(&encode_call(self.serial, path, member, body)).unwrap();
            self.read()
        }

        fn read(&mut self) -> Message {
            read_message(&mut self.stream).unwrap().unwrap()
        }
    }

    fn display(server: &Server) -> BufReader<UnixStream> {
        BufReader::new(server.connect_display().unwrap())
    }

    fn input(display: &mut BufReader<UnixStream>) -> Option<Input> {
        let mut line = String::new();
        display.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn at(x: i32, y: i32, w: i32, h: i32) -> Option<Input> {
        Some(Input { cursor: Some((x, y, w, h)) })
    }

    #[test]
    fn text_goes_to_the_focused_input() {
        let server = Server::default();
        let mut display = display(&server);
        assert_eq!(input(&mut display), None);

        let mut program = Program::connect(&server);
        assert_eq!(program.call("/org/freedesktop/DBus", "Hello", &()).body::<String>().unwrap(), ":1.1");
        let reply = program.call("/org/freedesktop/IBus", "CreateInputContext", &"test");
        let path = reply.body::<zvariant::OwnedObjectPath>().unwrap().to_string();
        program.call(&path, "FocusIn", &());
        assert_eq!(input(&mut display), Some(Input { cursor: None }));
        program.call(&path, "SetCursorLocation", &(90, 236, 1, 68));
        assert_eq!(input(&mut display), at(90, 236, 1, 68));
        program.call(&path, "SetCursorLocationRelative", &(18, 256, 20, 36));
        assert_eq!(input(&mut display), at(18, 256, 20, 36));
        assert!(!program.call(&path, "ProcessKeyEvent", &(97u32, 30u32, 0u32)).body::<bool>().unwrap());

        let preedit = Composition { preedit: "你hao".into(), cursor: (3, 4), ..Default::default() };
        send_line(display.get_mut(), &preedit).unwrap();
        let signal = program.read();
        assert_eq!((signal.kind, signal.member.as_str()), (SIGNAL, "UpdatePreeditText"));
        let (_, cursor, visible) = signal.body::<(OwnedValue, u32, bool)>().unwrap();
        assert_eq!((cursor, visible), (2, true));

        let commit = Composition { commit: "你好".into(), ..Default::default() };
        send_line(display.get_mut(), &commit).unwrap();
        assert!(!program.read().body::<(OwnedValue, u32, bool)>().unwrap().2);
        let text = program.read().body::<(OwnedValue,)>().unwrap().0;
        let Value::Structure(text) = &*text else { panic!("不是 IBusText") };
        assert_eq!(text.fields()[2], Value::from("你好"));

        drop(program); // 程序退出后不再接收文字
        assert_eq!(input(&mut display), None);
    }

    #[test]
    fn passwords_bypass_the_input_method() {
        let server = Server::default();
        let mut display = display(&server);
        input(&mut display);
        let mut program = Program::connect(&server);
        let path = "/org/freedesktop/IBus/InputContext_1";
        assert_eq!(program.call(path, "FocusIn", &()).kind, ERROR); // 还没建
        program.call("/org/freedesktop/IBus", "CreateInputContext", &"test");
        program.call(path, "FocusIn", &());
        assert!(input(&mut display).is_some());
        program.call(path, "Set", &(INPUT_CONTEXT, "ContentType", Value::new((8u32, 0u32))));
        assert_eq!(input(&mut display), None);
    }
}
