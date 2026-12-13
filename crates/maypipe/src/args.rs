//! Prepares the command-line arguments passed to waypipe.

use std::{ffi::OsString, path::Path};

use crate::{i18n::pick, remote::tools};

/// Single-letter ssh options that take a value, see `man ssh`.
const SSH_OPTIONS_WITH_VALUE: &str = "BbcDEeFIiJLlmOoPpQRSWw";

/// ssh allows options after the host (`ssh host -p 22`), but waypipe takes them for a remote
/// command, so no terminal is allocated and no shell opens. Move them in front of the host.
pub fn move_ssh_options_before_host(mut args: Vec<OsString>) -> Vec<OsString> {
    if let Some((_, host)) = locate_host(&args) {
        let end = skip_options(&args, host + 1);
        args[host..end].rotate_left(1);
    }
    args
}

/// Takes out one of maypipe's own options and returns whether it was there. Anything after the host
/// belongs to the remote program and does not count.
pub fn take_option(args: &mut Vec<OsString>, names: &[&str]) -> bool {
    let end = locate_host(args).map_or(args.len(), |(start, _)| start);
    let found = args[..end].iter().position(|arg| names.iter().any(|name| arg == name));
    found.map(|at| args.remove(at)).is_some()
}

/// Adds options to every ssh connection.
pub fn add_ssh_options(args: &mut Vec<OsString>, options: [OsString; 4]) {
    if let Some((start, _)) = locate_host(args) {
        args.splice(start..start, options);
    }
}

/// Starts the remote waypipe through `start.sh`, which explains what is missing and lets remote
/// programs use the Mac's input method. `tray` is the tray's session name, which marks the programs
/// it is responsible for, see `tray/mod.rs`.
///
/// Remote machines often set variables such as `GTK_IM_MODULE=fcitx`, which makes programs use the
/// remote input method and show its candidate window on the remote screen. Without them, programs
/// receive text from the Mac's input method over Wayland.
///
/// `ibus` is the socket of the local IBus service: X11 programs do not have that protocol and use
/// IBus instead, which ssh forwards to here, see `ibus.rs`.
pub fn set_remote_environment(
    mut args: Vec<OsString>,
    ibus: Option<&Path>,
    tray: Option<&str>,
) -> Vec<OsString> {
    let Some((start, _)) = locate_host(&args) else { return args };
    if has_remote_bin(&args[..start]) {
        return args;
    }
    let mut variables = String::new();
    if let Some(local) = ibus {
        // The local directory name is random, so reuse it to keep the remote one unique too.
        let session = local.parent().and_then(Path::file_name).unwrap_or_default().to_string_lossy();
        let remote = format!("/tmp/{session}-ibus");
        args.splice(start..start, ["-R".into(), format!("{remote}:{}", local.display()).into()]);
        variables = format!("ibus={remote}");
    }
    let mut command = start_script(&variables);
    if let Some(session) = tray {
        command.insert_str(0, &format!("env MAYPIPE_SESSION={session} "));
    }
    args.splice(0..0, ["--remote-bin".into(), command.into()]);
    args
}

/// The ssh arguments that check whether the program can be started, and explain what is missing if
/// not. `None` if the user specified the remote waypipe.
pub fn remote_check(args: &[OsString]) -> Option<Vec<OsString>> {
    let (start, host) = locate_host(args)?;
    if has_remote_bin(&args[..start]) {
        return None;
    }
    let mut check = args[start..=host].to_vec();
    check.push(start_script("check=1").into());
    check.extend(runs_x11(args).then(|| "--xwls".into()));
    check.push("server".into());
    check.extend(args[host + 1..].iter().find(|arg| *arg != "--").cloned());
    Some(check)
}

/// Whether the user specified the remote waypipe, which is then left alone.
fn has_remote_bin(options: &[OsString]) -> bool {
    options.iter().any(|arg| arg.to_string_lossy().starts_with("--remote-bin"))
}

fn start_script(variables: &str) -> String {
    let chinese = pick("", "1");
    let script = include_str!("remote/start.sh");
    let tools = tools::variables();
    format!("{} sh", inline_script(&format!("chinese={chinese} check= ibus= {tools} {variables}\n{script}")))
}

/// Turns a script into a single command, to be followed by `$0` and the other arguments.
pub fn inline_script(script: &str) -> String {
    let lines: Vec<_> =
        script.lines().filter(|line| !line.is_empty() && !line.trim_start().starts_with('#')).collect();
    format!("sh -c '{}'", lines.join("\n"))
}

/// Whether waypipe is asked for something that needs no remote machine.
pub fn has_other_mode(args: &[OsString]) -> bool {
    const OTHER: [&str; 7] = ["server", "client", "bench", "-h", "--help", "-V", "--version"];
    args.iter().any(|arg| OTHER.iter().any(|other| arg == other))
}

/// Whether X11 programs will be run.
pub fn runs_x11(args: &[OsString]) -> bool {
    locate_host(args).is_some_and(|(start, _)| args[..start].iter().any(|a| a == "--xwls"))
}

/// Whether a program to run follows the host. The arguments must already be in order.
pub fn has_program(args: &[OsString]) -> bool {
    locate_host(args).is_some_and(|(_, host)| args[host + 1..].iter().any(|arg| arg != "--"))
}

/// Takes out ssh's options and host, for opening another connection to the same machine. The
/// arguments must already be in order.
pub fn ssh_destination(args: &[OsString]) -> Option<Vec<OsString>> {
    let (start, host) = locate_host(args)?;
    Some(args[start..=host].to_vec())
}

/// Returns where the ssh arguments start and where the host is.
fn locate_host(args: &[OsString]) -> Option<(usize, usize)> {
    let is_mode = |i: &usize| args[*i] == "ssh" && (*i == 0 || args[*i - 1] != "--ssh-bin");
    let start = (0..args.len()).find(is_mode)? + 1;
    let host = skip_options(args, start);
    (host < args.len()).then_some((start, host))
}

fn skip_options(args: &[OsString], mut at: usize) -> usize {
    while let Some(len) = option_len(args, at) {
        at += len;
    }
    at
}

/// If there is an ssh option at `at`, returns how many arguments it takes up including its value.
/// `--` ends the options and is not one itself.
fn option_len(args: &[OsString], at: usize) -> Option<usize> {
    let letters = args.get(at)?.to_str()?.strip_prefix('-')?;
    if letters.is_empty() || letters.starts_with('-') {
        return None;
    }
    // Forms like -p1922 and -vp 1922: anything after the first letter that takes a value is that
    // value.
    let value_in_next =
        letters.find(|c| SSH_OPTIONS_WITH_VALUE.contains(c)).is_some_and(|i| i + 1 == letters.len());
    Some(if value_in_next { 2.min(args.len() - at) } else { 1 })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn moved(line: &str) -> String {
        let args = line.split(' ').map(OsString::from).collect();
        move_ssh_options_before_host(args).join(" ".as_ref()).into_string().unwrap()
    }

    #[test]
    fn options_after_the_host_are_moved() {
        assert_eq!(moved("ssh u@h -p1922"), "ssh -p1922 u@h");
        assert_eq!(moved("ssh u@h -p 1922 foot"), "ssh -p 1922 u@h foot");
        assert_eq!(moved("-c zstd ssh -v u@h -p 22 -C foot -a"), "-c zstd ssh -v -p 22 -C u@h foot -a");
        assert_eq!(moved("ssh u@h -vp 22"), "ssh -vp 22 u@h");
    }

    #[test]
    fn everything_else_is_left_alone() {
        for line in [
            "ssh u@h",
            "ssh -p 22 u@h foot --title x -e y",
            "ssh u@h foot -p 1",
            "ssh u@h -- foot -p 1",
            "ssh -p",
            "ssh",
            "--version",
        ] {
            assert_eq!(moved(line), line);
        }
    }

    #[test]
    fn tray_option_is_taken_only_before_the_host() {
        for (line, taken, rest) in [
            ("--tray -c zstd ssh u@h foot", true, "-c zstd ssh u@h foot"),
            ("--xwls --tray ssh u@h foot --tray", true, "--xwls ssh u@h foot --tray"),
            ("ssh u@h foot --tray", false, "ssh u@h foot --tray"),
            ("--tray https://x@h", true, "https://x@h"),
        ] {
            let mut args: Vec<_> = line.split(' ').map(OsString::from).collect();
            assert_eq!(take_option(&mut args, &["--tray"]), taken, "{line}");
            assert_eq!(args.join(" ".as_ref()), rest);
        }
    }

    #[test]
    fn only_programs_with_a_tray_are_marked() {
        let remote_bin = |tray| {
            let args = ["ssh", "u@h", "foot"].map(OsString::from).to_vec();
            set_remote_environment(args, None, tray)[1].to_string_lossy().into_owned()
        };
        assert!(remote_bin(Some("maypipe-ab")).starts_with("env MAYPIPE_SESSION=maypipe-ab sh -c"));
        assert!(!remote_bin(None).contains("MAYPIPE_SESSION"));
    }

    #[test]
    fn destination_is_options_plus_host() {
        let args: Vec<_> = "-c zstd ssh -p 22 u@h foot -x".split(' ').map(OsString::from).collect();
        assert_eq!(ssh_destination(&args).unwrap(), ["-p", "22", "u@h"]);
        assert!(has_program(&args));
        assert!(!has_program(&args[..6]));
        assert_eq!(ssh_destination(&["client".into()]), None);
    }

    #[test]
    fn remote_input_method_variables_are_dropped_only_for_ssh() {
        let added = |line: &str| {
            let args: Vec<_> = line.split(' ').map(OsString::from).collect();
            set_remote_environment(args.clone(), None, None).len() - args.len()
        };
        assert_eq!(added("-c zstd ssh u@h foot"), 2);
        assert_eq!(added("--remote-bin /opt/waypipe ssh u@h"), 0);
        assert_eq!(added("--remote-bin=/opt/waypipe ssh u@h"), 0);
        assert_eq!(added("ssh u@h tool --remote-bin x"), 2);
        assert_eq!(added("client"), 0);
    }

    #[test]
    fn x11_programs_reach_the_local_ibus() {
        let args: Vec<_> = "--xwls ssh -p 22 u@h xterm --xwls".split(' ').map(OsString::from).collect();
        assert!(runs_x11(&args));
        assert!(!runs_x11(&args[1..]));
        let args = set_remote_environment(args, Some(Path::new("/var/maypipe-ab/ibus")), None);
        assert!(args[1].to_str().unwrap().contains("ibus=/tmp/maypipe-ab-ibus\n"));
        assert_eq!(args[3..7], ["ssh", "-R", "/tmp/maypipe-ab-ibus:/var/maypipe-ab/ibus", "-p"]);
    }

    #[test]
    fn the_check_names_the_program() {
        let check = |line: &str| {
            let args: Vec<_> = line.split(' ').map(OsString::from).collect();
            remote_check(&args).map(|args| [&args[..3], &args[4..]].concat().join(" ".as_ref()))
        };
        assert_eq!(check("--xwls ssh -p 22 u@h -- xterm -x").unwrap(), "-p 22 u@h --xwls server xterm");
        assert_eq!(check("--remote-bin x ssh -p 22 u@h foot"), None);
    }

    #[test]
    fn remote_script_can_be_quoted() {
        assert!(!include_str!("remote/start.sh").contains('\''));
    }

    #[test]
    fn ssh_bin_value_is_not_the_mode() {
        assert_eq!(moved("--ssh-bin ssh ssh u@h -p1"), "--ssh-bin ssh ssh -p1 u@h");
    }
}
