//! Poses as the remote IBus input method so that programs can use the input method of the computer
//! that shows them.
//!
//! X11 programs lack Wayland's input method protocol, and older versions of Qt may not use it on
//! Wayland either. But GTK and Qt both include an IBus client whose address can be set with an
//! environment variable, so programs take this for ibus-daemon. In maypipe the main process listens
//! locally and ssh forwards the remote socket to it, see its `args.rs`.
//!
//! There is no way to tell which window or display process an IBus connection belongs to, so all
//! displays are told about the text field, and the one with keyboard focus sends back the input
//! method's results.

pub mod dbus;

use std::{
    collections::HashMap,
    io::{self, BufRead, BufReader, Write},
    net::Shutdown,
    os::unix::net::{UnixListener, UnixStream},
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use zvariant::{ObjectPath, OwnedValue, Value};

use dbus::{
    authenticate, read_message, AnyError, Client, Message, Target, METHOD_CALL, METHOD_RETURN, SIGNAL,
};

/// The result of one input method action.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct Composition {
    /// Committed text.
    pub commit: String,
    /// Text still being composed; empty if there is none.
    pub preedit: String,
    /// The cursor or selection in `preedit`, as a range of bytes.
    pub cursor: (usize, usize),
}

/// The text field receiving text in a program.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Input {
    /// The cursor's position in pixels from the window's top-left corner: x, y, width, height.
    /// Empty until the program reports it.
    pub cursor: Option<(i32, i32, i32, i32)>,
}

const SERVICE: &str = "org.freedesktop.IBus";
const INPUT_CONTEXT: &str = "org.freedesktop.IBus.InputContext";
const CONTEXT_PATH: &str = "/org/freedesktop/IBus/InputContext_";
const IBUS: Target = Target { service: SERVICE, path: "/org/freedesktop/IBus", interface: SERVICE };

/// The IBus service.
#[derive(Clone, Default)]
pub struct Server(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
    /// Connections to the displays
    displays: Vec<UnixStream>,
    last_context: u32,
    contexts: HashMap<u32, InputContext>,
    focused: Option<u32>,
}

struct InputContext {
    client: Arc<Client>,
    input: Input,
    password: bool,
    /// The program wants the composition signal that includes a mode. It only recognizes one of the
    /// two, and shows nothing for the other.
    preedit_mode: bool,
}

impl State {
    /// The text field receiving text. Password fields bypass the input method.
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

    /// Changes a text field, and notifies the displays only if its state changed.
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
    /// Waits for programs to connect at `path`.
    pub fn start(path: &Path) -> io::Result<Self> {
        let server = Self::default();
        let listener = UnixListener::bind(path)?;
        let this = server.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let this = this.clone();
                std::thread::spawn(move || {
                    if let Err(err) = this.serve(stream) {
                        tracing::warn!("IBus connection error: {err}");
                    }
                });
            }
        });
        Ok(server)
    }

    /// Returns a connection for one display, which reads [`Input`] from it and writes back
    /// [`Composition`].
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

    /// Hands the text fields to another IBus service as if they all belonged to one program, and
    /// passes back what is typed there. Programs only connect when they start, so they can stay
    /// here while the displays change. Returns when the connection to the other service closes.
    pub fn forward(&self, stream: UnixStream) -> Result<(), AnyError> {
        dbus::request_login(&stream)?;
        let other = Arc::new(Client::new(stream.try_clone()?));
        let mut reader = BufReader::new(stream);
        dbus::connect(&mut reader, &other)?;
        let created = other.call(&IBUS, "CreateInputContext", &"maypipe")?;
        let path = loop {
            let message = read_message(&mut reader)?.ok_or("the input method closed the connection")?;
            if message.reply_to == created && message.kind == METHOD_RETURN {
                break message.body::<zvariant::OwnedObjectPath>()?.to_string();
            }
        };

        let display = self.connect_display()?;
        let result = Self::pass_back(display.try_clone()?, other, &mut reader, path);
        // or this server would keep telling it about text fields
        let _ = display.shutdown(Shutdown::Both);
        result
    }

    fn pass_back(
        mut display: UnixStream,
        other: Arc<Client>,
        reader: &mut impl io::Read,
        path: String,
    ) -> Result<(), AnyError> {
        let to_other = other.clone();
        read_lines(display.try_clone()?, move |input: Option<Input>| {
            let context = Target { service: SERVICE, path: &path, interface: INPUT_CONTEXT };
            let result = match input {
                Some(Input { cursor }) => {
                    to_other.call(&context, "FocusIn", &()).and_then(|_| match cursor {
                        Some(cursor) => to_other.call(&context, "SetCursorLocationRelative", &cursor),
                        None => Ok(0),
                    })
                }
                None => to_other.call(&context, "FocusOut", &()),
            };
            if let Err(err) = result {
                tracing::debug!("failed to pass on a text field: {err}");
            }
        });
        while let Some(message) = read_message(reader)? {
            let composition = match (message.kind, message.member.as_str()) {
                (SIGNAL, "CommitText") => {
                    let (text,) = message.body::<(OwnedValue,)>()?;
                    Composition { commit: text_of(&text), ..Default::default() }
                }
                (SIGNAL, "UpdatePreeditText" | "UpdatePreeditTextWithMode") => {
                    let (text, cursor, visible) = message.body::<(OwnedValue, u32, bool)>()?;
                    let text = if visible { text_of(&text) } else { String::new() };
                    // IBus counts characters, we count bytes.
                    let end = text.char_indices().nth(cursor as usize).map_or(text.len(), |(at, _)| at);
                    Composition { preedit: text, cursor: (end, end), ..Default::default() }
                }
                _ => continue,
            };
            send_line(&mut display, &composition)?;
        }
        Ok(())
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn compose(&self, composition: &Composition) {
        let state = self.state();
        let Some((id, context)) = state.active() else { return };
        if let Err(err) = context.compose(id, composition) {
            // the program just exited; its connection thread cleans up
            tracing::debug!("failed to send text: {err}");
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
        // Programs may only act on text fields they created.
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
            // Keys meant for the input method were already intercepted on the Mac.
            "ProcessKeyEvent" => return client.reply(call, &false),
            "GetAll" => return client.reply(call, &HashMap::<&str, Value>::new()),
            "FocusIn" => self.state().update(|s| s.focused = Some(id)),
            "FocusOut" => self.state().update(|s| s.focused = s.focused.filter(|&f| f != id)),
            "Destroy" => self.state().update(|s| drop(s.contexts.remove(&id))),
            // The former is relative to the X11 screen, the latter to the window; older versions of
            // Qt use the latter with IBus on Wayland.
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
                        // IBUS_INPUT_PURPOSE_PASSWORD and PIN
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
            // Clear the composed text first, or some programs keep both.
            self.send_preedit(&path, "", 0)?;
            let body = (ibus_text(commit, false),);
            self.client.signal(Some(SERVICE), &path, INPUT_CONTEXT, "CommitText", &body)?;
        }
        if commit.is_empty() || !preedit.is_empty() {
            self.send_preedit(&path, preedit, cursor.1)?;
        }
        Ok(())
    }

    /// `cursor` is a byte position, while IBus wants a character index.
    fn send_preedit(&self, path: &ObjectPath, text: &str, cursor: usize) -> Result<(), AnyError> {
        let cursor = text.get(..cursor).map_or(0, |before| before.chars().count() as u32);
        let (text, visible) = (ibus_text(text, true), !text.is_empty());
        if self.preedit_mode {
            // 0: drop unfinished text on losing focus, as the Mac side does too.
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

/// IBus wraps text as `(type name, attachments, text, attributes)`.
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

/// The text in an `IBusText`, see [`ibus_text`].
fn text_of(value: &Value) -> String {
    match value {
        Value::Structure(text) => match text.fields().get(2) {
            Some(Value::Str(text)) => text.to_string(),
            _ => String::new(),
        },
        Value::Value(inner) => text_of(inner),
        _ => String::new(),
    }
}

// ---- To the displays, one JSON object per line ----

pub fn send_line(stream: &mut UnixStream, value: &impl Serialize) -> io::Result<()> {
    let mut line = serde_json::to_vec(value)?;
    line.push(b'\n');
    stream.write_all(&line)
}

/// Reads lines on a background thread until the other side exits.
pub fn read_lines<T: DeserializeOwned>(stream: UnixStream, handle: impl Fn(T) + Send + 'static) {
    std::thread::spawn(move || {
        for line in BufReader::new(stream).lines().map_while(Result::ok) {
            match serde_json::from_str(&line) {
                Ok(value) => handle(value),
                Err(err) => tracing::warn!("unrecognized internal message: {err}"),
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

    /// Walk through real client messages: log in, create a text field, enter text.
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
        let Value::Structure(text) = &*text else { panic!("not an IBusText") };
        assert_eq!(text.fields()[2], Value::from("你好"));

        drop(program); // receives no more text after the program exits
        assert_eq!(input(&mut display), None);
    }

    #[test]
    fn programs_can_be_handed_to_another_input_method() {
        let (ours, mac) = (Server::default(), Server::default());
        let mut display = display(&mac);
        assert_eq!(input(&mut display), None);
        let (stream, theirs) = UnixStream::pair().unwrap();
        let serving = mac.clone();
        std::thread::spawn(move || serving.serve(theirs).unwrap());
        let (forwarding, forwarded) = (ours.clone(), stream.try_clone().unwrap());
        let forwarder = std::thread::spawn(move || forwarding.forward(forwarded).unwrap());

        let mut program = Program::connect(&ours);
        let reply = program.call("/org/freedesktop/IBus", "CreateInputContext", &"test");
        let path = reply.body::<zvariant::OwnedObjectPath>().unwrap().to_string();
        program.call(&path, "FocusIn", &());
        assert_eq!(input(&mut display), Some(Input { cursor: None }));
        program.call(&path, "SetCursorLocationRelative", &(18, 256, 20, 36));
        assert_eq!(input(&mut display), at(18, 256, 20, 36));

        let preedit = Composition { preedit: "你hao".into(), cursor: (3, 4), ..Default::default() };
        send_line(display.get_mut(), &preedit).unwrap();
        let (text, cursor, _) = program.read().body::<(OwnedValue, u32, bool)>().unwrap();
        assert_eq!((text_of(&text), cursor), ("你hao".to_owned(), 2));
        send_line(display.get_mut(), &Composition { commit: "你好".into(), ..Default::default() }).unwrap();
        let commit = std::iter::repeat_with(|| program.read()).find(|m| m.member == "CommitText").unwrap();
        assert_eq!(text_of(&commit.body::<(OwnedValue,)>().unwrap().0), "你好");

        // when that display goes, the other one no longer hears of the program
        stream.shutdown(Shutdown::Both).unwrap();
        assert_eq!(input(&mut display), None);
        forwarder.join().unwrap();
    }

    #[test]
    fn passwords_bypass_the_input_method() {
        let server = Server::default();
        let mut display = display(&server);
        input(&mut display);
        let mut program = Program::connect(&server);
        let path = "/org/freedesktop/IBus/InputContext_1";
        assert_eq!(program.call(path, "FocusIn", &()).kind, ERROR); // not created yet
        program.call("/org/freedesktop/IBus", "CreateInputContext", &"test");
        program.call(path, "FocusIn", &());
        assert!(input(&mut display).is_some());
        program.call(path, "Set", &(INPUT_CONTEXT, "ContentType", Value::new((8u32, 0u32))));
        assert_eq!(input(&mut display), None);
    }
}
