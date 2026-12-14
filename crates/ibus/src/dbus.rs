//! Sending and receiving D-Bus messages, limited to what input methods and the tray need.

use std::{
    io::{self, BufRead, Read, Write},
    os::unix::net::UnixStream,
    sync::{Mutex, MutexGuard, PoisonError},
};

use serde::Serialize;
use zvariant::{
    serialized::{Context, Data},
    to_bytes, DynamicType, Endian, ObjectPath, Signature, Value,
};

pub type AnyError = Box<dyn std::error::Error + Send + Sync>;

pub const METHOD_CALL: u8 = 1;
pub const METHOD_RETURN: u8 = 2;
pub const ERROR: u8 = 3;
pub const SIGNAL: u8 = 4;
const NO_REPLY_EXPECTED: u8 = 1;
/// Tray icons are the largest; several sizes together can take a few hundred KB.
const MAX_MESSAGE: usize = 8 << 20;

// Numbers of the header fields
const PATH: u8 = 1;
const INTERFACE: u8 = 2;
const MEMBER: u8 = 3;
const ERROR_NAME: u8 = 4;
const REPLY_SERIAL: u8 = 5;
const DESTINATION: u8 = 6;
const SENDER: u8 = 7;
const SIGNATURE: u8 = 8;

type Header<'a> = (u8, u8, u8, u8, u32, u32, Vec<(u8, Value<'a>)>);

/// A received message, reduced to the parts that are used.
pub struct Message {
    pub kind: u8,
    flags: u8,
    serial: u32,
    /// The call this is a reply to
    pub reply_to: u32,
    pub path: String,
    pub member: String,
    pub sender: String,
    pub destination: String,
    endian: Endian,
    body: Vec<u8>,
}

impl Message {
    /// Extracts the arguments by type.
    pub fn body<T: serde::de::DeserializeOwned + zvariant::Type>(&self) -> Result<T, AnyError> {
        let data = Data::new(&self.body[..], Context::new_dbus(self.endian, 0));
        Ok(data.deserialize::<T>()?.0)
    }
}

/// ssh has already authenticated the connection and only the user can reach the socket, so accept
/// everyone.
pub fn authenticate(reader: &mut impl BufRead, client: &Client) -> Result<(), AnyError> {
    const GUID: &str = "6d617970697065206d61797069706520";
    let mut line = String::new();
    loop {
        line.clear();
        if reader.by_ref().take(4096).read_line(&mut line)? == 0 {
            return Ok(());
        }
        let mut words = line.trim_start_matches('\0').split_whitespace();
        let answer = match (words.next(), words.nth(1)) {
            (Some("BEGIN"), _) => return Ok(()),
            (Some("AUTH"), Some(_)) => format!("OK {GUID}\r\n"),
            (Some("AUTH"), None) => "REJECTED EXTERNAL\r\n".into(),
            // includes requests to pass file descriptors, which cannot cross ssh
            _ => "ERROR\r\n".into(),
        };
        client.stream().0.write_all(answer.as_bytes())?;
    }
}

/// Requests authentication. The other end is `systemd-stdio-bridge` and ssh has already confirmed
/// our identity, so anonymous will do.
pub fn request_login(mut stream: &UnixStream) -> io::Result<()> {
    stream.write_all(b"\0AUTH ANONYMOUS 6d617970697065\r\n")
}

/// Waits for the bus to accept authentication, then connects to it as a client.
pub fn connect(reader: &mut impl BufRead, client: &Client) -> Result<(), AnyError> {
    let mut line = String::new();
    // The remote shell's startup files may print something first.
    while !line.starts_with("OK ") {
        line.clear();
        if reader.by_ref().take(4096).read_line(&mut line)? == 0 || line.starts_with("REJECTED") {
            return Err("no bus, or access denied".into());
        }
    }
    client.stream().0.write_all(b"BEGIN\r\n")?;
    client.call(&BUS, "Hello", &())?;
    Ok(())
}

/// Returns `None` when the connection closes.
pub fn read_message(reader: &mut impl Read) -> Result<Option<Message>, AnyError> {
    let mut buf = vec![0; 16];
    match reader.read_exact(&mut buf) {
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        result => result?,
    }
    let endian = match buf[0] {
        b'l' => Endian::Little,
        b'B' => Endian::Big,
        _ => return Err("not a D-Bus message".into()),
    };
    let word = |at: usize| {
        let bytes = buf[at..at + 4].try_into().expect("exactly four bytes");
        match endian {
            Endian::Little => u32::from_le_bytes(bytes),
            Endian::Big => u32::from_be_bytes(bytes),
        }
    };
    let (body_len, fields_len) = (word(4) as usize, word(12) as usize);
    if body_len.saturating_add(fields_len) > MAX_MESSAGE {
        return Err("message too long".into());
    }
    let header_len = (16 + fields_len).next_multiple_of(8);
    buf.resize(header_len + body_len, 0);
    reader.read_exact(&mut buf[16..])?;

    let body = buf.split_off(header_len);
    let data = Data::new(&buf[..], Context::new_dbus(endian, 0));
    let (_, kind, flags, _, _, serial, fields) = data.deserialize::<Header>()?.0;
    let text = |wanted: u8| {
        fields.iter().find(|(code, _)| *code == wanted).map_or(String::new(), |(_, value)| match value {
            Value::Str(s) => s.to_string(),
            Value::ObjectPath(p) => p.to_string(),
            _ => String::new(),
        })
    };
    let (path, member, sender, destination) = (text(PATH), text(MEMBER), text(SENDER), text(DESTINATION));
    let reply_to = fields.iter().find_map(|(code, value)| match value {
        Value::U32(serial) if *code == REPLY_SERIAL => Some(*serial),
        _ => None,
    });
    let reply_to = reply_to.unwrap_or_default();
    Ok(Some(Message { kind, flags, serial, reply_to, path, member, sender, destination, endian, body }))
}

fn encode<B: Serialize + DynamicType>(
    kind: u8,
    serial: u32,
    fields: Vec<(u8, Value)>,
    body: &B,
) -> Result<Vec<u8>, zvariant::Error> {
    let context = Context::new_dbus(Endian::Little, 0);
    let signature = body.signature();
    let body = if signature == Signature::Unit { Vec::new() } else { to_bytes(context, body)?.to_vec() };
    let header: Header = (b'l', kind, 0, 1, body.len() as u32, serial, fields);
    let mut message = to_bytes(context, &header)?.to_vec();
    if signature != Signature::Unit {
        // The body is just the arguments one after another and the signature must not have outer
        // parentheses, but zvariant always adds them, so write this field ourselves.
        let signature = signature.to_string_no_parens();
        message.resize(message.len().next_multiple_of(8), 0);
        message.extend([SIGNATURE, 1, b'g', 0, signature.len() as u8]);
        message.extend(signature.as_bytes());
        message.push(0);
        let fields_len = (message.len() - 16) as u32;
        message[12..16].copy_from_slice(&fields_len.to_le_bytes());
    }
    message.resize(message.len().next_multiple_of(8), 0);
    message.extend(body);
    Ok(message)
}

/// The object to call.
pub struct Target<'a> {
    pub service: &'a str,
    pub path: &'a str,
    pub interface: &'a str,
}

/// The bus itself.
pub const BUS: Target = Target {
    service: "org.freedesktop.DBus",
    path: "/org/freedesktop/DBus",
    interface: "org.freedesktop.DBus",
};

/// The writing end of a connection and the serial of the last message.
pub struct Client(Mutex<(UnixStream, u32)>);

impl Client {
    pub fn new(stream: UnixStream) -> Self {
        Self(Mutex::new((stream, 0)))
    }

    fn stream(&self) -> MutexGuard<'_, (UnixStream, u32)> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn send<B: Serialize + DynamicType>(
        &self,
        kind: u8,
        fields: Vec<(u8, Value)>,
        body: &B,
    ) -> Result<u32, AnyError> {
        let mut guard = self.stream();
        let (stream, serial) = &mut *guard;
        *serial += 1;
        stream.write_all(&encode(kind, *serial, fields, body)?)?;
        Ok(*serial)
    }

    /// Returns the serial of this call; `reply_to` in the reply will be the same.
    pub fn call<B: Serialize + DynamicType>(
        &self,
        target: &Target,
        member: &str,
        body: &B,
    ) -> Result<u32, AnyError> {
        let fields = vec![
            (PATH, Value::ObjectPath(ObjectPath::try_from(target.path)?)),
            (INTERFACE, target.interface.into()),
            (MEMBER, member.into()),
            (DESTINATION, target.service.into()),
        ];
        self.send(METHOD_CALL, fields, body)
    }

    fn answer<'a, B: Serialize + DynamicType>(
        &self,
        kind: u8,
        call: &'a Message,
        mut fields: Vec<(u8, Value<'a>)>,
        body: &B,
    ) -> Result<(), AnyError> {
        if call.flags & NO_REPLY_EXPECTED != 0 {
            return Ok(());
        }
        fields.push((REPLY_SERIAL, call.serial.into()));
        if call.sender.is_empty() {
            // Programs connect here directly, with no bus in between
            fields.push((SENDER, call.destination.as_str().into()));
        } else {
            fields.push((DESTINATION, call.sender.as_str().into()));
        }
        self.send(kind, fields, body)?;
        Ok(())
    }

    pub fn reply<B: Serialize + DynamicType>(&self, call: &Message, body: &B) -> Result<(), AnyError> {
        self.answer(METHOD_RETURN, call, Vec::new(), body)
    }

    /// An unsupported method.
    pub fn reply_unknown(&self, call: &Message) -> Result<(), AnyError> {
        let name = "org.freedesktop.DBus.Error.UnknownMethod";
        self.answer(ERROR, call, vec![(ERROR_NAME, name.into())], &())
    }

    pub fn signal<B: Serialize + DynamicType>(
        &self,
        sender: Option<&str>,
        path: &ObjectPath,
        interface: &str,
        member: &str,
        body: &B,
    ) -> Result<(), AnyError> {
        let mut fields = vec![
            (PATH, Value::ObjectPath(path.clone())),
            (INTERFACE, interface.into()),
            (MEMBER, member.into()),
        ];
        fields.extend(sender.map(|sender| (SENDER, sender.into())));
        self.send(SIGNAL, fields, body)?;
        Ok(())
    }
}

/// Makes a call as a program would, for tests.
#[cfg(test)]
pub fn encode_call<B: Serialize + DynamicType>(serial: u32, path: &str, member: &str, body: &B) -> Vec<u8> {
    let path = ObjectPath::try_from(path).unwrap();
    let fields = vec![(PATH, Value::ObjectPath(path)), (MEMBER, member.into())];
    encode(METHOD_CALL, serial, fields, body).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature_has_no_outer_parentheses() {
        let message = encode(SIGNAL, 1, vec![(MEMBER, "Test".into())], &(1u32, (true, "x"))).unwrap();
        let field = b"\x08\x01g\0\x05u(bs)\0";
        assert!(message.windows(field.len()).any(|w| w == field));
        let message = read_message(&mut &message[..]).unwrap().unwrap();
        assert_eq!(message.member, "Test");
        assert_eq!(message.body::<(u32, (bool, String))>().unwrap(), (1, (true, "x".into())));
    }
}
