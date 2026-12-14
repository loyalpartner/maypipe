//! Keeps programs for `maypipe relay`, whichever connection started them.
//!
//! One process in the background serves everything a user keeps. It has a directory with:
//!
//!     control       where the commands below connect to it
//!     programs      for `waypipe server`, see `serve` in main.rs
//!     display       a link to the display's socket, only there while a display is connected
//!     address       where programs find the Mac's input method
//!
//! A command sends one line and gets lines back. The connections of `run` and `attach` stay open for
//! as long as the program or the display is there.

use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Write},
    os::unix::{
        fs::{symlink, DirBuilderExt, MetadataExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    rc::Rc,
    time::Duration,
};

use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::{watch, Notify},
    task::{spawn_local, LocalSet},
    time::{interval, sleep, timeout},
};

const CONTROL: &str = "control";
const ADDRESS: &str = "address";
/// Links to the sockets of the Mac's input method
const IBUS: &str = "ibus-";
/// What `attach` exits with when another display has taken over.
const REPLACED: u8 = 10;
const STARTING: Duration = Duration::from_secs(5);
const STOPPING: Duration = Duration::from_secs(3);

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

/// Stays with a program until it ends or is to be stopped.
async fn hold(dir: &Path, args: &[OsString]) -> io::Result<ExitCode> {
    let [name, program @ ..] = args else { return Ok(ExitCode::FAILURE) };
    let mut control = connect_or_start(dir).await?;
    let name = name.to_string_lossy().replace('\n', " ");
    control.write_all(format!("run {name}\n").as_bytes()).await?;
    let mut answer = [0];
    control.read_exact(&mut answer).await?; // the sockets are there

    // In a process group of its own, so that all of it can be stopped.
    let mut command = tokio::process::Command::new(&program[0]);
    let mut child = command.args(&program[1..]).process_group(0).spawn()?;
    let group = child.id().unwrap_or_default();
    tokio::select! {
        status = child.wait() => { status?; }
        _ = control.read(&mut answer) => {
            signal("TERM", group);
            if timeout(STOPPING, child.wait()).await.is_err() {
                signal("KILL", group);
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn signal(name: &str, group: u32) {
    // the shell always has it
    let _ = Command::new("sh").arg("-c").arg(format!("kill -s {name} -{group}")).status();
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

/// When the network is lost, nothing tells us. But the ssh server takes its sockets with it.
async fn until_gone(socket: &OsStr) {
    let mut checks = interval(Duration::from_secs(3));
    let name = socket.to_string_lossy();
    loop {
        checks.tick().await;
        let open = fs::read_to_string("/proc/net/unix");
        if open.is_ok_and(|open| !open.lines().any(|line| line.ends_with(&*name))) {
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
    UnixStream::connect(dir.join(CONTROL)).await
}

async fn connect_or_start(dir: &Path) -> io::Result<UnixStream> {
    if let Ok(control) = connect(dir).await {
        return Ok(control);
    }
    prepare(dir)?;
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
fn prepare(dir: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let (found, own) = (fs::symlink_metadata(dir)?, fs::metadata("/proc/self")?);
    if !found.is_dir() || found.uid() != own.uid() || found.mode() & 0o077 != 0 {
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
    let socket = |name: &str| {
        let path = dir.join(name);
        let _ = fs::remove_file(&path);
        path
    };
    // left over if the last one was killed
    for entry in fs::read_dir(dir)?.flatten() {
        if entry.file_name().to_string_lossy().starts_with(IBUS) {
            let _ = fs::remove_file(entry.path());
        }
    }
    let keeper = Rc::new(Keeper {
        dir: dir.into(),
        programs: RefCell::default(),
        last_id: Cell::new(0),
        display: watch::Sender::new(0),
        connections: Rc::default(),
        changed: Notify::new(),
    });
    let programs = UnixListener::bind(socket("programs"))?;
    let display = socket("display");
    File::create(dir.join(ADDRESS))?;
    let control = UnixListener::bind(socket(CONTROL))?;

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
            for name in [CONTROL, "programs", "display"] {
                socket(name);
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
        if !ibus.is_empty() {
            self.offer_ibus(count, ibus)?;
        }
        let mut nothing = [0];
        tokio::select! {
            _ = stream.read(&mut nothing) => {}
            _ = current.changed() => return stream.write_all(b"replaced\n").await,
        }
        if *self.display.borrow() == count {
            let _ = fs::remove_file(&link);
        }
        Ok(())
    }

    /// GTK and Qt watch this file and connect again when it changes. GTK only does so if the address
    /// is a different one, and Qt only if it is still the same file.
    fn offer_ibus(&self, count: u32, ibus: &str) -> io::Result<()> {
        let link = |count| self.dir.join(format!("{IBUS}{count}"));
        let _ = fs::remove_file(link(count - 1));
        let _ = fs::remove_file(link(count));
        symlink(ibus, link(count))?;
        let mut file = OpenOptions::new().write(true).truncate(true).open(self.dir.join(ADDRESS))?;
        let (path, pid) = (link(count), std::process::id());
        // in one piece, for those that read it at the first change
        let address = format!("IBUS_ADDRESS=unix:path={}\nIBUS_DAEMON_PID={pid}\n", path.display());
        file.write_all(address.as_bytes())
    }
}
