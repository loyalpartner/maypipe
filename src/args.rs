//! 整理交给 waypipe 的命令行参数。

use std::{ffi::OsString, path::Path};

/// 需要带值的 ssh 单字母选项，见 `man ssh`。
const SSH_OPTIONS_WITH_VALUE: &str = "BbcDEeFIiJLlmOoPpQRSWw";

/// ssh 允许把选项写在主机后面（`ssh host -p 22`），waypipe 却会把它们当成远端命令，
/// 结果不分配终端、进不了 shell。这里把它们挪到主机前面。
pub fn move_ssh_options_before_host(mut args: Vec<OsString>) -> Vec<OsString> {
    if let Some((_, host)) = locate_host(&args) {
        let end = skip_options(&args, host + 1);
        args[host..end].rotate_left(1);
    }
    args
}

/// 让远端程序用 Mac 的输入法。
///
/// 远端常设 `GTK_IM_MODULE=fcitx` 之类的变量，程序会因此去找远端的输入法，候选框出现在远端自己的屏幕上。
/// 去掉它们，程序才会用 Wayland 协议接收 Mac 输入法的文字。
///
/// `ibus` 是本地 IBus 服务的 socket：X11 程序没有上述协议，改用 IBus，经 ssh 转发到这里，见 `ibus.rs`。
pub fn use_mac_input_method(mut args: Vec<OsString>, ibus: Option<&Path>) -> Vec<OsString> {
    let Some((start, _)) = locate_host(&args) else { return args };
    // 用户自己指定了远端的 waypipe 时不改。
    if args[..start].iter().any(|a| a.to_string_lossy().starts_with("--remote-bin")) {
        return args;
    }
    const WAYPIPE: &str = "env -u GTK_IM_MODULE -u QT_IM_MODULE -u QT_IM_MODULES waypipe";
    let mut remote_bin = WAYPIPE.to_owned();
    if let Some(local) = ibus {
        // 本地目录名是随机的，借来让远端的也不重名。
        let session = local.parent().and_then(Path::file_name).unwrap_or_default().to_string_lossy();
        let remote = format!("/tmp/{session}-ibus");
        args.splice(start..start, ["-R".into(), format!("{remote}:{}", local.display()).into()]);
        let script: Vec<_> =
            include_str!("remote_ibus.sh").lines().filter(|line| !line.starts_with('#')).collect();
        remote_bin = format!("sh -c '{}' {remote}", script.join("\n"));
    }
    args.splice(0..0, ["--remote-bin".into(), remote_bin.into()]);
    args
}

/// 是否要运行 X11 程序。
pub fn runs_x11(args: &[OsString]) -> bool {
    locate_host(args).is_some_and(|(start, _)| args[..start].iter().any(|a| a == "--xwls"))
}

/// 取出 ssh 的选项和主机，用来另开一条到同一台机器的连接。参数须已整理过顺序。
pub fn ssh_destination(args: &[OsString]) -> Option<Vec<OsString>> {
    let (start, host) = locate_host(args)?;
    Some(args[start..=host].to_vec())
}

/// 返回 ssh 参数的起点和主机的位置。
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

/// `at` 处若是 ssh 选项，返回它连同值一共占几个参数。`--` 表示选项结束，不算选项。
fn option_len(args: &[OsString], at: usize) -> Option<usize> {
    let letters = args.get(at)?.to_str()?.strip_prefix('-')?;
    if letters.is_empty() || letters.starts_with('-') {
        return None;
    }
    // 形如 -p1922、-vp 1922：第一个带值的字母后面若还有内容，那就是它的值。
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
    fn destination_is_options_plus_host() {
        let args: Vec<_> = "-c zstd ssh -p 22 u@h foot -x".split(' ').map(OsString::from).collect();
        assert_eq!(ssh_destination(&args).unwrap(), ["-p", "22", "u@h"]);
        assert_eq!(ssh_destination(&["client".into()]), None);
    }

    #[test]
    fn remote_input_method_variables_are_dropped_only_for_ssh() {
        let added = |line: &str| {
            let args: Vec<_> = line.split(' ').map(OsString::from).collect();
            use_mac_input_method(args.clone(), None).len() - args.len()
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
        let args = use_mac_input_method(args, Some(Path::new("/var/maypipe-ab/ibus")));
        assert!(args[1].to_str().unwrap().ends_with("' /tmp/maypipe-ab-ibus"));
        assert_eq!(args[3..7], ["ssh", "-R", "/tmp/maypipe-ab-ibus:/var/maypipe-ab/ibus", "-p"]);
    }

    #[test]
    fn remote_script_can_be_quoted() {
        assert!(!include_str!("remote_ibus.sh").contains('\''));
    }

    #[test]
    fn ssh_bin_value_is_not_the_mode() {
        assert_eq!(moved("--ssh-bin ssh ssh u@h -p1"), "--ssh-bin ssh ssh -p1 u@h");
    }
}
