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
/// With `relay` the programs keep running without us, see `remote/relay.rs`.
///
/// `ibus` is the socket of the local IBus service: X11 programs do not have that protocol and use
/// IBus instead, which ssh forwards to here, see `ibus.rs`.
pub fn set_remote_environment(
    mut args: Vec<OsString>,
    ibus: Option<&Path>,
    tray: Option<&str>,
    relay: bool,
) -> Vec<OsString> {
    let Some((start, _)) = locate_host(&args) else { return args };
    if has_remote_bin(&args) {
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
    if relay {
        variables += " relay=show";
    }
    let mut command = start_script(&variables);
    if let Some(session) = tray {
        command.insert_str(0, &format!("env MAYPIPE_SESSION={session} "));
    }
    args.splice(0..0, ["--remote-bin".into(), command.into()]);
    args
}

/// The ssh arguments that check whether the program can be started, and explain what is missing if
/// not. `None` if the user specified the remote waypipe. The arguments must already be in order.
pub fn remote_check(args: &[OsString], relay: bool) -> Option<Vec<OsString>> {
    let (start, host) = locate_host(args)?;
    if has_remote_bin(args) {
        return None;
    }
    let mut check = args[start..=host].to_vec();
    check.push(start_script(if relay { "check=1 relay=show" } else { "check=1" }).into());
    check.extend(runs_x11(args).then(|| "--xwls".into()));
    check.extend(compression(&args[..start]).into_iter().flat_map(|name| ["--compress".into(), name.into()]));
    check.push("server".into());
    check.extend(program_name(&args[host + 1..]).map(Into::into));
    Some(check)
}

/// The remote shell interprets the command, which can be a whole script such as `cd x && foot`. Only
/// take a plain name out of it, so that checking runs none of it.
fn program_name(command: &[OsString]) -> Option<&str> {
    let first = command.iter().find(|arg| *arg != "--")?.to_str()?.split_whitespace().next()?;
    let plain = |c: char| c.is_alphanumeric() || "/._-+~".contains(c);
    first.chars().all(plain).then_some(first)
}

/// The value of waypipe's `-c`.
fn compression(options: &[OsString]) -> Option<&str> {
    let mut options = options.iter().filter_map(|arg| arg.to_str());
    while let Some(option) = options.next() {
        if option == "-c" || option == "--compress" {
            return options.next();
        }
        let value = option.strip_prefix("--compress=").or_else(|| option.strip_prefix("-c"));
        if value.is_some() {
            return value;
        }
    }
    None
}

/// Whether the user specified the remote waypipe, which is then left alone.
pub fn has_remote_bin(args: &[OsString]) -> bool {
    let given = |arg: &OsString| arg.to_string_lossy().starts_with("--remote-bin");
    locate_host(args).is_some_and(|(start, _)| args[..start].iter().any(given))
}

pub fn start_script(variables: &str) -> String {
    let chinese = pick("", "1");
    let script = include_str!("remote/start.sh");
    let tools = tools::variables();
    inline_script(&format!("chinese={chinese} check= ibus= relay= {tools} {variables}\n{script}"))
}

/// Turns a script into a single command that any remote login shell can run, to be followed by the
/// script's arguments. csh does not allow line breaks inside quotes, and fish treats backslashes in
/// them differently, so anything special is encoded for `printf`.
pub fn inline_script(script: &str) -> String {
    let mut encoded = String::new();
    for c in script.chars() {
        match c {
            '\n' => encoded += "\\n",
            '\\' | '\'' | '!' => encoded += &format!("\\0{:03o}", c as u32),
            c => encoded.push(c),
        }
    }
    format!(r#"sh -c 'script=$1; shift; eval "$(printf %b "$script")"' sh '{encoded}'"#)
}

/// The ssh program to run, which can be chosen with one of waypipe's options.
pub fn ssh_program(args: &[OsString]) -> OsString {
    let end = locate_host(args).map_or(0, |(start, _)| start);
    let option = args[..end].iter().position(|arg| arg == "--ssh-bin");
    option.map_or_else(|| "ssh".into(), |at| args[at + 1].clone())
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

/// What follows the host. The arguments must already be in order.
pub fn after_host(args: &[OsString]) -> &[OsString] {
    locate_host(args).map_or(&[], |(_, host)| &args[host + 1..])
}

/// Whether the remote shell will run several commands, so the exit status may not be waypipe's.
pub fn runs_several(args: &[OsString]) -> bool {
    let Some((_, host)) = locate_host(args) else { return false };
    args[host + 1..].iter().any(|arg| arg.to_string_lossy().contains([';', '&', '|', '\n']))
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
            set_remote_environment(args, None, tray, false)[1].to_string_lossy().into_owned()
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
            set_remote_environment(args.clone(), None, None, false).len() - args.len()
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
        let args = set_remote_environment(args, Some(Path::new("/var/maypipe-ab/ibus")), None, false);
        assert!(args[1].to_str().unwrap().contains(r"ibus=/tmp/maypipe-ab-ibus\n"));
        assert_eq!(args[3..7], ["ssh", "-R", "/tmp/maypipe-ab-ibus:/var/maypipe-ab/ibus", "-p"]);
    }

    #[test]
    fn relay_is_marked_for_the_remote_script() {
        let script = |relay| {
            let args = ["ssh", "u@h", "foot"].map(OsString::from).to_vec();
            set_remote_environment(args, None, None, relay)[1].to_string_lossy().into_owned()
        };
        assert!(script(true).contains(" relay=show\\n"));
        assert!(!script(false).contains("relay=show"));
        let args = ["ssh", "-p", "22", "u@h", "2"].map(OsString::from);
        assert_eq!(after_host(&args), ["2"]);
    }

    #[test]
    fn the_check_names_the_program() {
        let check = |line: &str| {
            let args: Vec<_> = line.split(' ').map(OsString::from).collect();
            remote_check(&args, false).map(|args| [&args[..3], &args[4..]].concat().join(" ".as_ref()))
        };
        assert_eq!(check("--xwls ssh -p 22 u@h -- xterm -x").unwrap(), "-p 22 u@h --xwls server xterm");
        assert_eq!(check("--remote-bin x ssh -p 22 u@h foot"), None);
    }

    #[test]
    fn the_check_knows_the_compression() {
        for options in ["-c zstd", "-czstd", "--compress zstd", "--compress=zstd"] {
            let args: Vec<_> = format!("{options} ssh u@h").split(' ').map(OsString::from).collect();
            let check = remote_check(&args, true).unwrap();
            assert!(check[1].to_string_lossy().contains("relay=show"));
            assert_eq!(check[2..], ["--compress", "zstd", "server"]);
        }
    }

    #[test]
    fn checking_runs_nothing() {
        let name = |command: &str| program_name(&[command.into()]).map(str::to_owned);
        assert_eq!(name("foot --title x").as_deref(), Some("foot"));
        assert_eq!(name("cd x && foot").as_deref(), Some("cd"));
        assert_eq!(name("foot; rm x"), None);
        assert_eq!(name("$(rm x)"), None);
        assert_eq!(name("foot>x"), None);
    }

    #[test]
    fn several_commands_are_recognized() {
        let several = |command: &str| runs_several(&["ssh", "u@h", command].map(OsString::from));
        assert!(several("wayland-info | head"));
        assert!(several("foot; true"));
        assert!(!several("foot --title x"));
    }

    #[test]
    fn scripts_survive_every_shell() {
        let script = "# it's a comment\nprintf '%s|' \"$@\"; printf '100%% \\\\ ! \\t.'\nexit 3";
        let command = format!("{} a 'b c'", inline_script(script));
        assert!(!command.contains('\n'));
        for shell in ["sh", "bash", "zsh", "tcsh"] {
            let output = std::process::Command::new(shell).args(["-c", &command]).output().unwrap();
            assert_eq!(String::from_utf8_lossy(&output.stdout), "a|b c|100% \\ ! \t.", "{shell}");
            assert_eq!(output.status.code(), Some(3), "{shell}");
        }
    }

    #[test]
    fn ssh_bin_value_is_not_the_mode() {
        assert_eq!(moved("--ssh-bin ssh ssh u@h -p1"), "--ssh-bin ssh ssh -p1 u@h");
        let program = |line: &str| ssh_program(&line.split(' ').map(OsString::from).collect::<Vec<_>>());
        assert_eq!(program("--ssh-bin /bin/x ssh u@h"), "/bin/x");
        assert_eq!(program("ssh u@h foot --ssh-bin x"), "ssh");
    }
}
