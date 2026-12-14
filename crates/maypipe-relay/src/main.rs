//! Keeps remote Wayland programs running while no display is connected.
//!
//! It sits between the two ends of waypipe: `waypipe server`, next to the programs, connects to our
//! socket, and we connect to the socket that leads to `waypipe client` on the other machine. While
//! that one is there, messages pass through and we remember the windows. When it goes away we take
//! its place, so that programs notice nothing but a window nobody looks at. Once it is back, we show
//! all windows on it again.

mod alone;
mod follow;
mod keep;
mod protocol;
mod restore;
mod session;
mod state;
#[cfg(test)]
mod tests;
mod wire;

use std::{
    cell::Cell,
    env,
    ffi::OsString,
    io::{
        self,
        ErrorKind::{BrokenPipe, ConnectionAborted, ConnectionReset},
    },
    os::unix::fs::MetadataExt,
    path::Path,
    process::ExitCode,
    rc::Rc,
    time::Duration,
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    task::LocalSet,
    time::{sleep_until, timeout, Instant},
};

use session::{Screen, Session};
use wire::{Greeting, GREETING};

const CHUNK: usize = 256 * 1024;
/// With more than this waiting to be sent, nothing further is read from the other side.
const MAX_WAITING: usize = 1024 * 1024;
const RETRY: Duration = Duration::from_millis(500);
/// After an error, trying again at once is unlikely to help.
const RETRY_AFTER_ERROR: Duration = Duration::from_secs(5);
/// How often to look for a new display while connected. When a laptop changes networks, it connects
/// again long before its old connection is known to be dead.
const CHECK: Duration = Duration::from_secs(1);
const LAST_WORDS: Duration = Duration::from_secs(1);

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    if let Some(result) = keep::command(&args).await {
        return result.unwrap_or_else(|err| {
            eprintln!("maypipe-relay: {err}");
            ExitCode::FAILURE
        });
    }
    let [socket, display] = &args[..] else {
        eprintln!("Usage: maypipe-relay SOCKET DISPLAY_SOCKET");
        eprintln!("  SOCKET          created here, for waypipe --socket SOCKET server PROGRAM");
        eprintln!(
            "  DISPLAY_SOCKET  leads to waypipe client; it may come and go, and a new one replaces the old"
        );
        return ExitCode::from(2);
    };
    let served = match UnixListener::bind(socket) {
        Ok(listener) => LocalSet::new().run_until(serve(listener, display.as_ref(), Rc::default())).await,
        Err(err) => Err(err),
    };
    match served {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("maypipe-relay: {}: {err}", socket.to_string_lossy());
            ExitCode::FAILURE
        }
    }
}

/// `connections` is kept at the number of programs that are connected.
async fn serve(listener: UnixListener, display: &Path, connections: Rc<Cell<usize>>) -> io::Result<()> {
    let display: Rc<Path> = display.into();
    let screen = Rc::new(Cell::new(Screen::default()));
    for id in 1.. {
        let (program, _) = listener.accept().await?;
        let (display, screen, connections) = (display.clone(), screen.clone(), connections.clone());
        connections.set(connections.get() + 1);
        tokio::task::spawn_local(async move {
            match relay(id, program, &display, screen).await {
                // The usual end: it left while something was still on its way to it.
                Err(err) if matches!(err.kind(), ConnectionReset | BrokenPipe) => {}
                Err(err) => eprintln!("program {id}: {err}"),
                Ok(()) => {}
            }
            connections.set(connections.get() - 1);
        });
    }
    Ok(())
}

/// Serves one program until it ends.
async fn relay(id: u32, mut program: UnixStream, path: &Path, screen: Rc<Cell<Screen>>) -> io::Result<()> {
    let mut greeting = [0; GREETING];
    program.read_exact(&mut greeting).await?;
    let mut session = Session::new(Greeting::parse(greeting)?, screen);
    let (mut from_program, mut to_program) = program.split();
    let mut display: Option<UnixStream> = None;
    let mut identity = None;
    let mut retry = Instant::now();
    let mut next_check = retry;
    let (mut input, mut events) = (vec![0; CHUNK], vec![0; CHUNK]);
    loop {
        if display.is_none() && Instant::now() >= retry {
            retry = Instant::now() + RETRY;
            if let Ok(stream) = UnixStream::connect(path).await {
                identity = socket_identity(path);
                next_check = Instant::now() + CHECK;
                display = Some(stream);
                session.attach();
            }
        }
        let Some(connected) = &mut display else {
            tokio::select! {
                read = from_program.read(&mut input), if session.accepts_requests() => match read? {
                    0 => return Ok(()),
                    length => session.program_sent(&input[..length])?,
                },
                sent = to_program.write(&session.to_program.bytes), if !session.to_program.bytes.is_empty() => {
                    session.to_program.sent(sent?);
                }
                () = sleep_until(retry) => {}
            }
            continue;
        };
        let (mut from_display, mut to_display) = connected.split();
        let room = session.to_display.bytes.len() < MAX_WAITING;
        let lost = tokio::select! {
            read = from_program.read(&mut input), if room && session.accepts_requests() => match read? {
                0 => {
                    let _ = timeout(LAST_WORDS, to_display.write_all(&session.to_display.bytes)).await;
                    return Ok(());
                }
                length => session.program_sent(&input[..length]).map(|()| None)?,
            },
            sent = to_program.write(&session.to_program.bytes), if !session.to_program.bytes.is_empty() => {
                session.to_program.sent(sent?);
                None
            }
            read = from_display.read(&mut events), if session.to_program.bytes.len() < MAX_WAITING => match read {
                Ok(0) => Some((RETRY, "disconnected".into())),
                Ok(length) => {
                    let result = session.display_sent(&events[..length]);
                    if session.quit {
                        return Ok(());
                    }
                    result.err().map(|err| match err.kind() {
                        ConnectionAborted => (RETRY, "closed".into()),
                        _ => (RETRY_AFTER_ERROR, err.to_string()),
                    })
                }
                Err(err) => Some((RETRY, err.to_string())),
            },
            sent = to_display.write(&session.to_display.bytes), if !session.to_display.bytes.is_empty() => {
                match sent {
                    Ok(length) => {
                        session.to_display.sent(length);
                        None
                    }
                    Err(err) => Some((RETRY, err.to_string())),
                }
            }
            () = sleep_until(next_check) => {
                next_check = Instant::now() + CHECK;
                let current = socket_identity(path);
                (current.is_some() && current != identity).then(|| (Duration::ZERO, "replaced by a new one".into()))
            }
        };
        if let Some((delay, reason)) = lost {
            eprintln!("program {id}: the display is gone: {reason}");
            display = None;
            retry = Instant::now() + delay;
            session.detach();
        }
    }
}

fn socket_identity(path: &Path) -> Option<(u64, u64)> {
    std::fs::metadata(path).ok().map(|socket| (socket.dev(), socket.ino()))
}
