//! Sends waypipe and xwayland-satellite to remote machines that do not have them, or whose waypipe is
//! too old for what is being started.
//!
//! The release comes with an archive of static Linux builds for each architecture next to the
//! maypipe executable, made by `packaging/homebrew/remote-tools.sh`. They are separate files because
//! waypipe is under the GPL and maypipe is not. Builds from source do not have them, and then
//! `start.sh` only says what is missing.
//!
//! `start.sh` notices that something is missing and exits with the status in [`BUNDLED`] for the
//! machine's architecture. We then send the archive and start over, so nothing is slower when
//! everything is already there. Where starting over would not work, [`prepare`] asks first.

use std::{
    ffi::OsString,
    fs::File,
    os::unix::process::CommandExt,
    path::PathBuf,
    process::{Command, ExitStatus, Stdio},
};

use crate::{
    args,
    i18n::{pick, tr},
};

/// The architectures as `uname -m` prints them, and the statuses `start.sh` asks for them with.
const BUNDLED: [(&str, i32); 2] = [("x86_64", 213), ("aarch64", 214)];
/// The directory on the remote side, followed by the architecture there. Every version has its own,
/// because programs may still be running from the others.
const NAME: &str = concat!("tools-", env!("CARGO_PKG_VERSION"));
/// Set after starting over, so that it only happens once.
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
pub fn prepare(args: &[OsString]) -> Result<Option<i32>, String> {
    let Some(check) = args::remote_check(args) else { return Ok(None) };
    let status = Command::new(args::ssh_program(args))
        .args(check)
        .stdin(Stdio::null())
        .status()
        .map_err(|err| err.to_string())?;
    let ready = status.success() || send_if_missing(status, args)?;
    Ok((!ready).then(|| status.code().unwrap_or(1)))
}

/// Sends the archive if that is what `start.sh` exited for, and returns whether it did.
pub fn send_if_missing(status: ExitStatus, args: &[OsString]) -> Result<bool, String> {
    let missing = BUNDLED.into_iter().find(|(_, missing)| status.code() == Some(*missing));
    let Some(path) = missing.and_then(|(arch, _)| bundled(arch)) else { return Ok(false) };
    let Some(ssh) = args::ssh_destination(args) else { return Ok(false) };
    let Some((host, options)) = ssh.split_last() else { return Ok(false) };
    eprintln!(
        "{}",
        pick(
            "maypipe: copying waypipe to ~/.cache/maypipe on the remote machine, only needed once...",
            "maypipe: 正在把 waypipe 传到远端的 ~/.cache/maypipe，只需要一次…",
        )
    );
    let failed = |reason: String| {
        tr!("could not copy waypipe to the remote machine: {reason}", "没能把 waypipe 传到远端: {reason}")
    };
    let archive = File::open(&path).map_err(|err| failed(err.to_string()))?;
    let script = format!("tools={NAME}\n{}", include_str!("receive_tools.sh"));
    let status = Command::new(args::ssh_program(args))
        .args(["-o", "ClearAllForwardings=yes"])
        .args(options.iter().filter(|option| *option != "-n")) // -n would replace the archive
        .arg("-T") // after the user's options, because a terminal would corrupt the archive
        .arg(host)
        .arg(args::inline_script(&script))
        .stdin(Stdio::from(archive))
        .status()
        .map_err(|err| failed(err.to_string()))?;
    if status.success() {
        Ok(true)
    } else {
        Err(failed(status.to_string()))
    }
}

/// Runs the same command again. Only returns if that fails.
pub fn start_over() -> std::io::Error {
    match std::env::current_exe() {
        Ok(exe) => Command::new(exe).args(std::env::args_os().skip(1)).env(SENT, "1").exec(),
        Err(err) => err,
    }
}

/// The archive for an architecture, or `None` if there is none or it has just been sent.
fn bundled(arch: &str) -> Option<PathBuf> {
    if std::env::var_os(SENT).is_some() {
        return None;
    }
    let path = std::env::current_exe().ok()?.with_file_name(format!("linux-{arch}.tar.gz"));
    path.is_file().then_some(path)
}
