//! Sends our own waypipe and xwayland-satellite to remote machines. Our waypipe sends much less while
//! scrolling than an installed one, and does not depend on which version a distribution has.
//!
//! The release comes with an archive of static Linux builds for each architecture next to the
//! maypipe executable, made by `packaging/homebrew/remote-tools.sh`. They are separate files because
//! waypipe is under the GPL and maypipe is not. Builds from source do not have them and use what is
//! installed on the remote machine, as do machines they cannot be sent to.
//!
//! `start.sh` notices that they are missing and exits with the status in [`BUNDLED`] for the
//! machine's architecture. We then send the archive and start over, so nothing is slower when
//! they are already there. Where starting over would not work, [`prepare`] asks first.

use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
};

use crate::{
    args,
    i18n::{pick, tr},
};

/// The architectures as `uname -m` prints them, and the statuses `start.sh` asks for them with.
const BUNDLED: [(&str, i32); 2] = [("x86_64", 213), ("aarch64", 214)];
/// The directory on the remote side, followed by the architecture there. Every version has its own,
/// because programs may still be running from the others. The release sets it according to what is in
/// the archives.
const NAME: &str = match option_env!("MAYPIPE_TOOLS") {
    Some(name) => name,
    None => concat!("tools-", env!("CARGO_PKG_VERSION")),
};
/// Set after trying to send them, so that it only happens once.
const SENT: &str = "MAYPIPE_TOOLS_SENT";

/// The variables `start.sh` needs.
pub fn variables() -> String {
    let mut variables = format!("tools={NAME}");
    for (arch, status) in BUNDLED {
        let status = bundled(arch).map_or(String::new(), |_| status.to_string());
        variables += &format!(" {arch}={status}");
    }
    variables
}

/// Finds out whether the program can be started, without starting anything, and sends what is missing.
/// Returns the status to exit with if it cannot; the reason has been printed.
pub fn prepare(args: &[OsString], relay: bool) -> Result<Option<i32>, String> {
    let Some(check) = args::remote_check(args, relay) else { return Ok(None) };
    let status = Command::new(args::ssh_program(args))
        .args(check)
        .stdin(Stdio::null())
        .status()
        .map_err(|err| err.to_string())?;
    if !status.success() && send_if_missing(status, args) {
        return prepare(args, relay); // it may not have worked
    }
    Ok((!status.success()).then(|| status.code().unwrap_or(1)))
}

/// Sends the archive if that is what `start.sh` exited for, and returns whether it was. If that
/// fails, `start.sh` uses what is installed the next time.
pub fn send_if_missing(status: ExitStatus, args: &[OsString]) -> bool {
    let missing = BUNDLED.into_iter().find(|(_, missing)| status.code() == Some(*missing));
    let Some(archive) = missing.and_then(|(arch, _)| bundled(arch)) else { return false };
    let Some(ssh) = args::ssh_destination(args) else { return false };
    eprintln!(
        "{}",
        pick(
            "maypipe: copying waypipe to ~/.cache/maypipe on the remote machine, only needed once...",
            "maypipe: 正在把 waypipe 传到远端的 ~/.cache/maypipe，只需要一次…",
        )
    );
    if let Err(reason) = send(&archive, &ssh, &args::ssh_program(args)) {
        eprintln!("maypipe: {}", tr!("could not copy waypipe: {reason}", "没能传过去: {reason}"));
    }
    std::env::set_var(SENT, "1");
    true
}

fn send(archive: &Path, ssh: &[OsString], program: &OsStr) -> io::Result<()> {
    let (host, options) = ssh.split_last().ok_or(io::ErrorKind::InvalidInput)?;
    let script = format!("tools={NAME}\n{}", include_str!("receive_tools.sh"));
    let status = Command::new(program)
        .args(["-o", "ClearAllForwardings=yes"])
        .args(options.iter().filter(|option| *option != "-n")) // -n would replace the archive
        .arg("-T") // after the user's options, because a terminal would corrupt the archive
        .arg(host)
        .arg(args::inline_script(&script))
        .stdin(Stdio::from(File::open(archive)?))
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(status.to_string()))
    }
}

/// Runs the same command again. Only returns if that fails.
pub fn start_over() -> io::Error {
    match std::env::current_exe() {
        Ok(exe) => Command::new(exe).args(std::env::args_os().skip(1)).exec(),
        Err(err) => err,
    }
}

/// The archive for an architecture, or `None` if there is none or it has been tried already.
fn bundled(arch: &str) -> Option<PathBuf> {
    if std::env::var_os(SENT).is_some() {
        return None;
    }
    let path = std::env::current_exe().ok()?.with_file_name(format!("linux-{arch}.tar.gz"));
    path.is_file().then_some(path)
}
