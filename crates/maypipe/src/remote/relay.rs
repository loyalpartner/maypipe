//! `maypipe relay`: remote programs that go on running without a display.
//!
//! On the remote machine, `maypipe-relay` (its own crate) keeps them and shows them on the latest
//! connection. `start.sh` starts it.

use std::{
    ffi::OsString,
    io,
    process::{Command, ExitStatus},
    thread::sleep,
    time::Duration,
};

use crate::{args, i18n::pick, remote::tools};

pub const COMMAND: &str = "relay";
/// Marks the programs for the tray. It stays the same, unlike the name of a connection.
pub const SESSION: &str = "maypipe-relay";
/// What `start.sh` exits with when something is missing. Connecting again would not help.
const CANNOT_START: i32 = 127;
/// Set while connecting again.
const RECONNECTING: &str = "MAYPIPE_RECONNECTING";

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    /// Start a program if there is one, and show all of them.
    Show,
    List,
    Stop,
}

pub fn take_command(args: &mut Vec<OsString>) -> Option<Action> {
    args.first().filter(|arg| *arg == COMMAND)?;
    args.remove(0);
    let action = match args.first()?.to_str() {
        Some("list") => Action::List,
        Some("stop") => Action::Stop,
        _ => return Some(Action::Show),
    };
    args.remove(0);
    Some(action)
}

/// Lists or stops programs, and returns the status to exit with.
pub fn manage(args: &[OsString], action: Action) -> io::Result<i32> {
    let ssh = args::ssh_destination(args).ok_or(io::ErrorKind::InvalidInput)?;
    let name = if action == Action::List { "list" } else { "stop" };
    let status = Command::new(args::ssh_program(args))
        .args(&ssh)
        .arg(args::start_script(&format!("relay={name}")))
        .args(args::after_host(args)) // the number of one program
        .status()?;
    Ok(status.code().unwrap_or(1))
}

/// After a lost connection, the program is still running and must not be started a second time.
pub fn only_show_again(args: &mut Vec<OsString>) {
    if std::env::var_os(RECONNECTING).is_some() {
        args.truncate(args.len() - args::after_host(args).len());
    }
}

/// Otherwise it takes very long to notice that the network is gone.
pub fn ssh_options() -> [OsString; 4] {
    ["-o", "ServerAliveInterval=5", "-o", "ServerAliveCountMax=3"].map(Into::into)
}

/// Starts over if the connection was lost. Returns if it was not.
pub fn reconnect(status: ExitStatus, connected: bool) -> io::Result<()> {
    let again = std::env::var_os(RECONNECTING).is_some();
    if status.success() || status.code() == Some(CANNOT_START) || !(connected || again) {
        return Ok(());
    }
    if connected || !again {
        let text = pick(
            "maypipe: the connection was lost. The programs keep running; connecting again, Ctrl+C to stop...",
            "maypipe: 连接断了，程序还在那边运行。正在重连，按 Ctrl+C 停止…",
        );
        eprintln!("{text}");
    }
    std::env::set_var(RECONNECTING, "1");
    sleep(Duration::from_secs(2));
    Err(tools::start_over())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_comes_first() {
        let taken = |line: &str| {
            let mut args: Vec<_> = line.split(' ').map(OsString::from).collect();
            (take_command(&mut args), args.join(" ".as_ref()).into_string().unwrap())
        };
        assert_eq!(taken("relay --xwls ssh u@h foot"), (Some(Action::Show), "--xwls ssh u@h foot".into()));
        assert_eq!(taken("relay list ssh u@h"), (Some(Action::List), "ssh u@h".into()));
        assert_eq!(taken("relay stop ssh u@h 2"), (Some(Action::Stop), "ssh u@h 2".into()));
        assert_eq!(taken("ssh u@h relay"), (None, "ssh u@h relay".into()));
    }
}
