//! Keeps programs for `maypipe relay`, whichever connection started them.
//!
//! One process in the background serves everything a user keeps. It has a directory with:
//!
//!     control       where the commands below connect to it
//!     programs      for `waypipe server`, see `serve` in main.rs
//!     display       a link to the display's socket, only there while a display is connected
//!     keeper        a link to the program that does this, which other versions of maypipe can use
//!     address       where programs find the input method
//!     ibus          the input method, which passes text fields on to the display's
//!
//! A command sends one line and gets lines back. The connections of `run` and `attach` stay open for
//! as long as the program or the display is there.

use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs::{self, DirBuilder, File, OpenOptions},
    io,
    os::unix::{
        fs::{symlink, DirBuilderExt, MetadataExt},
        net::UnixStream as StdUnixStream,
    },
    path::{Path, PathBuf},
    process::{ExitCode, Stdio},
    rc::Rc,
    time::Duration,
};

use rustix::{
    event::{poll, PollFd, PollFlags, Timespec},
    process::{getuid, kill_process_group, test_kill_process_group, Pid, Signal},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    process::{Child, Command},
    sync::{watch, Notify},
    task::{spawn_local, LocalSet},
    time::{interval, sleep, timeout},
};

const CONTROL: &str = "control";
const KEEPER: &str = "keeper";
const ADDRESS: &str = "address";
const IBUS: &str = "ibus";
/// What `attach` exits with when another display has taken over.
const REPLACED: u8 = 10;
const STARTING: Duration = Duration::from_secs(5);
const STOPPING: Duration = Duration::from_secs(8);

/// Runs one of the commands. `None` if it is something else.
pub async fn command(args: &[OsString]) -> Option<io::Result<ExitCode>> {
    let [name, dir, rest @ ..] = args else { return None };
    let dir = Path::new(dir);
    Some(match (name.to_str()?, rest) {
        ("run", [_, ..]) => run(dir, rest),
        ("hold", [_, ..]) => hold(dir, rest).await,
        ("serve", []) => serve(dir).await,
        ("attach", [display]) => attach(dir, display, None).await,
        ("attach", [display, ibus]) => attach(dir, display, Some(ibus)).await,
        ("list", []) => ask(dir, "list\n").await,
        ("stop", []) => ask(dir, "stop\n").await,
        ("stop", [id]) => ask(dir, &format!("stop {}\n", id.to_string_lossy())).await,
        _ => return None,
    })
}

// ---- The commands ----

/// Starts a program and returns at once.
fn run(dir: &Path, program: &[OsString]) -> io::Result<ExitCode> {
    in_background()?.arg("hold").arg(dir).args(program).spawn()?;
    Ok(ExitCode::SUCCESS)
}

/// Stays with a program until it ends or is to be stopped, and exits with its status.
async fn hold(dir: &Path, args: &[OsString]) -> io::Result<ExitCode> {
    let [name, program @ ..] = args else { return Ok(ExitCode::FAILURE) };
    let name = name.to_string_lossy().replace('\n', " ");
    let mut control = match register(dir, &name).await {
        Ok(control) => control,
        Err(_) => register(dir, &name).await?, // the process in the background was just ending
    };

    // In a process group of its own, so that all of it can be stopped.
    let mut child = Command::new(&program[0]).args(&program[1..]).process_group(0).spawn()?;
    let group = child.id().and_then(|id| Pid::from_raw(id as i32)).ok_or(io::ErrorKind::NotFound)?;
    let mut nothing = [0];
    tokio::select! {
        status = child.wait() => {
            let _ = timeout(STOPPING, group_ended(group)).await;
            Ok(status?.code().map_or(ExitCode::FAILURE, |code| (code as u8).into()))
        }
        _ = control.read(&mut nothing) => {
            stop(&mut child, group).await;
            Ok(ExitCode::SUCCESS)
        }
    }
}

async fn stop(child: &mut Child, group: Pid) {
    let _ = kill_process_group(group, Signal::TERM);
    let all_ended = async {
        let _ = child.wait().await;
        group_ended(group).await;
    };
    if timeout(STOPPING, all_ended).await.is_err() {
        let _ = kill_process_group(group, Signal::KILL);
    }
}

/// waypipe usually ends first, while the program may still be saving something.
async fn group_ended(group: Pid) {
    while test_kill_process_group(group).is_ok() {
        sleep(Duration::from_millis(50)).await;
    }
}

/// The program can start when this returns.
async fn register(dir: &Path, name: &str) -> io::Result<UnixStream> {
    let mut control = connect_or_start(dir).await?;
    control.write_all(format!("run {name}\n").as_bytes()).await?;
    control.read_exact(&mut [0]).await?;
    Ok(control)
}

/// Shows everything on a display until that is gone, or there is nothing left to show.
async fn attach(dir: &Path, display: &OsStr, ibus: Option<&OsString>) -> io::Result<ExitCode> {
    let mut control = wait_for(dir).await?; // a program may just be starting it
    let ibus = ibus.map(|ibus| ibus.to_string_lossy()).unwrap_or_default();
    let request = format!("attach {}\t{ibus}\n", display.to_string_lossy());
    control.write_all(request.as_bytes()).await?;
    let mut answer = String::new();
    tokio::select! {
        read = control.read_to_string(&mut answer) => { read?; }
        () = until_gone(display) => {}
    }
    Ok(if answer == "replaced\n" { REPLACED.into() } else { ExitCode::SUCCESS })
}

/// Nothing tells us that the network is lost, but the ssh server takes its sockets with it. If
/// several sessions share a connection it keeps them, and only closes our output.
async fn until_gone(socket: &OsStr) {
    let mut checks = interval(Duration::from_secs(3));
    let name = socket.to_string_lossy();
    loop {
        checks.tick().await;
        let open = fs::read_to_string("/proc/net/unix");
        let output = io::stdout();
        let mut output = [PollFd::new(&output, PollFlags::empty())];
        let closed = poll(&mut output, Some(&Timespec::default())).is_ok_and(|events| events > 0);
        if closed || open.is_ok_and(|open| !open.lines().any(|line| line.ends_with(&*name))) {
            return;
        }
    }
}

async fn ask(dir: &Path, request: &str) -> io::Result<ExitCode> {
    let Ok(mut control) = connect(dir).await else { return Ok(ExitCode::SUCCESS) };
    control.write_all(request.as_bytes()).await?;
    let mut answer = String::new();
    control.read_to_string(&mut answer).await?;
    print!("{answer}");
    Ok(ExitCode::SUCCESS)
}

async fn connect(dir: &Path) -> io::Result<UnixStream> {
    check_private(dir)?;
    UnixStream::connect(dir.join(CONTROL)).await
}

async fn connect_or_start(dir: &Path) -> io::Result<UnixStream> {
    if let Ok(control) = connect(dir).await {
        return Ok(control);
    }
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    check_private(dir)?;
    // If several do this at once, only one of them stays.
    let log = File::create(dir.join("log"))?;
    in_background()?.arg("serve").arg(dir).stderr(log).spawn()?;
    wait_for(dir).await
}

async fn wait_for(dir: &Path) -> io::Result<UnixStream> {
    let started = async {
        loop {
            if let Ok(control) = connect(dir).await {
                return control;
            }
            sleep(Duration::from_millis(50)).await;
        }
    };
    timeout(STARTING, started).await.map_err(io::Error::from)
}

/// Not part of the connection's process group and without its output, so that it can end.
fn in_background() -> io::Result<Command> {
    let mut command = Command::new(std::env::current_exe()?);
    command.process_group(0).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    Ok(command)
}

/// Nobody else may get at the programs, and the directory may be in /tmp.
fn check_private(dir: &Path) -> io::Result<()> {
    let found = fs::symlink_metadata(dir)?;
    if !found.is_dir() || found.uid() != getuid().as_raw() || found.mode() & 0o077 != 0 {
        return Err(io::Error::other(format!("{} is not private", dir.display())));
    }
    Ok(())
}

// ---- The process in the background ----

struct Keeper {
    dir: PathBuf,
    programs: RefCell<BTreeMap<u32, Program>>,
    last_id: Cell<u32>,
    /// Counts the displays there have been; a change tells the earlier ones that they are replaced.
    display: watch::Sender<u32>,
    /// Windows can stay open after the program that was started has ended.
    connections: Rc<Cell<usize>>,
    changed: Notify,
    ibus: ibus::Server,
}

struct Program {
    name: String,
    stop: Rc<Notify>,
}

async fn serve(dir: &Path) -> io::Result<ExitCode> {
    let lock = OpenOptions::new().create(true).append(true).open(dir.join("lock"))?;
    if lock.try_lock().is_err() {
        return Ok(ExitCode::SUCCESS);
    }
    let fresh = |name: &str| {
        let path = dir.join(name);
        let _ = fs::remove_file(&path);
        path
    };
    let keeper = Rc::new(Keeper {
        dir: dir.into(),
        programs: RefCell::default(),
        last_id: Cell::new(0),
        display: watch::Sender::new(0),
        connections: Rc::default(),
        changed: Notify::new(),
        // Programs connect to the input method only once, so they get one that stays.
        ibus: ibus::Server::start(&fresh(IBUS))?,
    });
    let programs = UnixListener::bind(fresh("programs"))?;
    let display = fresh("display");
    let address = format!(
        "IBUS_ADDRESS=unix:path={}\nIBUS_DAEMON_PID={}\n",
        dir.join(IBUS).display(),
        std::process::id()
    );
    fs::write(dir.join(ADDRESS), address)?;
    symlink(std::env::current_exe()?, fresh(KEEPER))?;
    let control = UnixListener::bind(fresh(CONTROL))?;

    let local = LocalSet::new();
    let connections = keeper.connections.clone();
    local.spawn_local(async move { super::serve(programs, &display, connections).await });
    local
        .run_until(async {
            let mut used = false;
            let mut checks = interval(Duration::from_secs(1));
            loop {
                tokio::select! {
                    stream = control.accept() => {
                        let (stream, keeper) = (stream?.0, keeper.clone());
                        spawn_local(async move {
                            if let Err(err) = keeper.answer(stream).await {
                                eprintln!("a command failed: {err}");
                            }
                        });
                    }
                    () = keeper.changed.notified() => used = true,
                    _ = checks.tick() => {
                        if used && keeper.programs.borrow().is_empty() && keeper.connections.get() == 0 {
                            break;
                        }
                    }
                }
            }
            for name in [CONTROL, "programs", "display", KEEPER, IBUS] {
                fresh(name);
            }
            Ok(ExitCode::SUCCESS)
        })
        .await
}

impl Keeper {
    async fn answer(&self, stream: UnixStream) -> io::Result<()> {
        let mut stream = BufReader::new(stream);
        let mut line = String::new();
        stream.read_line(&mut line).await?;
        let line = line.trim_end_matches('\n');
        let (command, rest) = line.split_once(' ').unwrap_or((line, ""));
        match command {
            "run" => self.run(stream, rest).await,
            "attach" => self.attach(stream, rest).await,
            "list" => {
                let mut list = String::new();
                for (id, program) in &*self.programs.borrow() {
                    list += &format!("{id}\t{}\n", program.name);
                }
                // A program may hand its windows to another process and end, which keeps them here.
                if list.is_empty() && self.connections.get() > 0 {
                    list += "-\twindows whose program has ended / 程序已结束，窗口还在\n";
                }
                stream.write_all(list.as_bytes()).await
            }
            "stop" => {
                let programs = self.programs.borrow();
                let chosen = programs.iter().filter(|(id, _)| rest.is_empty() || id.to_string() == rest);
                chosen.for_each(|(_, program)| program.stop.notify_one());
                Ok(())
            }
            _ => Ok(()),
        }
    }

    async fn run(&self, mut stream: BufReader<UnixStream>, name: &str) -> io::Result<()> {
        let id = self.last_id.get() + 1;
        self.last_id.set(id);
        let stop = Rc::new(Notify::new());
        self.programs.borrow_mut().insert(id, Program { name: name.into(), stop: stop.clone() });
        self.changed.notify_one();
        let result = async {
            stream.write_all(b"\n").await?;
            let mut nothing = [0];
            tokio::select! {
                _ = stream.read(&mut nothing) => {}
                () = stop.notified() => {
                    stream.shutdown().await?;
                    let _ = stream.read(&mut nothing).await?; // until it has ended
                }
            }
            Ok(())
        }
        .await;
        self.programs.borrow_mut().remove(&id);
        result
    }

    async fn attach(&self, mut stream: BufReader<UnixStream>, sockets: &str) -> io::Result<()> {
        let (display, ibus) = sockets.split_once('\t').unwrap_or((sockets, ""));
        self.display.send_modify(|count| *count += 1);
        let mut current = self.display.subscribe();
        let count = *current.borrow_and_update();
        let link = self.dir.join("display");
        let _ = fs::remove_file(&link);
        symlink(display, &link)?;
        // ended along with this display, or the other side would keep hearing about text fields
        let ime = (!ibus.is_empty()).then(|| self.forward_ibus(ibus)).transpose();
        let ime = ime.unwrap_or_else(|err| {
            eprintln!("the display's input method: {err}");
            None
        });
        let mut nothing = [0];
        let replaced = tokio::select! {
            _ = stream.read(&mut nothing) => false,
            _ = current.changed() => true,
        };
        if let Some(ime) = ime {
            let _ = ime.shutdown(std::net::Shutdown::Both);
        }
        if replaced {
            return stream.write_all(b"replaced\n").await;
        }
        if *self.display.borrow() == count {
            let _ = fs::remove_file(&link);
        }
        Ok(())
    }

    /// Passes the programs' text fields on to the display's input method, until the connection
    /// that this returns is shut down.
    fn forward_ibus(&self, ibus: &str) -> io::Result<StdUnixStream> {
        let stream = StdUnixStream::connect(ibus)?;
        let (server, theirs) = (self.ibus.clone(), stream.try_clone()?);
        std::thread::spawn(move || {
            if let Err(err) = server.forward(theirs) {
                eprintln!("the display's input method: {err}");
            }
        });
        Ok(stream)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stopping_waits_for_the_whole_group() {
        let dir = std::env::temp_dir().join(format!("maypipe-relay-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (ready, saved) = (dir.join("ready"), dir.join("saved"));
        // The first process ends at once, and the other one takes a while to save.
        let script = r#"(trap 'sleep 0.5; touch "$1"; exit' TERM; touch "$0"; while :; do sleep 0.05; done) &
            while :; do sleep 0.05; done"#;
        let mut command = Command::new("sh");
        let mut child = command.args(["-c", script]).args([&ready, &saved]).process_group(0).spawn().unwrap();
        while !ready.exists() {
            sleep(Duration::from_millis(10)).await;
        }
        let group = Pid::from_raw(child.id().unwrap() as i32).unwrap();
        stop(&mut child, group).await;
        let waited = saved.exists();
        fs::remove_dir_all(&dir).unwrap();
        assert!(waited);
    }
}
