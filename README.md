# maypipe

English | [中文](README.zh-CN.md)

Show Wayland programs from a remote Linux machine as native Mac windows, with one command. Like `waypipe`, but for the Mac.

![Demo: programs on a remote Linux machine shown as Mac windows](docs/demo-en.webp)

- Every program gets its own name and icon in the Dock and Cmd+Tab
- Type with your Mac's input method and keyboard layout
- Copy and paste text, images and files, or drag files to and from Finder
- Show tray icons in the Mac menu bar
- Nothing keeps running after you quit

## Install

On the Mac (Apple silicon, macOS 14 or later):

```bash
brew tap loyalpartner/maypipe https://github.com/loyalpartner/maypipe
brew install loyalpartner/maypipe/maypipe
```

Nothing needs to be installed on the remote machine. The first time, maypipe copies its own `waypipe` to `~/.cache/maypipe` there (Linux on x86_64 or ARM64), which makes scrolling smoother. To use the installed one instead, add `--remote-bin waypipe`.

To build from source instead, you need Rust and waypipe-darwin 0.11.3 or later. Builds from source don't copy anything, so install `waypipe` on the remote machine yourself:

```bash
brew install libxkbcommon J-x-Z/tap/waypipe-darwin
cargo install --path crates/maypipe
```

## Usage

```bash
maypipe ssh user@host                # open a shell; graphical programs started in it show up on the Mac
maypipe ssh user@host foot           # start one program
maypipe --xwls ssh user@host xterm   # X11 programs; needs Xwayland on the remote machine
maypipe --tray ssh user@host wechat  # show tray icons; needs systemd and ssh without a password prompt
maypipe -d ssh user@host             # keep a connection in the background for later commands to share
```

Other options are the same as in `waypipe`; write its own `-d` as `--debug`. See `maypipe --help` for more.

| Keys | Action |
|---|---|
| Cmd+C / V | Copy and paste, in terminals too |
| Cmd+W | Close the window |
| Cmd+Q | Quit the program; press again to force it |

### Keep programs running

Programs started with `maypipe relay` go on running when you close maypipe, the Mac sleeps or the network fails:

```bash
maypipe relay --xwls ssh user@host wechat   # start a program
maypipe relay ssh user@host                 # show everything that is still running, also on another Mac
maypipe relay list ssh user@host
maypipe relay stop ssh user@host            # end all of them, or one: add its number from the list
```

After a network failure the windows come back by themselves. Open menus are closed. Builds from source also need `maypipe-relay` on the remote machine: `cargo install --path crates/maypipe-relay` there.

### Tips

- **Choppy scrolling**: try `maypipe -c zstd ssh ...`, then `low_resolution` below.
- **Password logins**: run `maypipe -d ssh user@host` once, and later commands won't ask again. File transfers need this too.
- **Input methods in X11 programs**: GTK programs need the `ibus` package on the remote machine.
- **Problems**: set `MAYPIPE_LOG=debug` to see what is going on.

## Configuration

Optional, in `~/.config/maypipe/config.toml`. These are the defaults:

```toml
[display]
low_resolution = false        # send a quarter of the pixels: smoother on slow networks, less sharp

[scroll]
trackpad_speed = 1            # 0.1 to 10

[border]                      # tell remote windows from local ones
enabled = false
color = "pink"                # red, orange, yellow, green, cyan, blue, purple, pink or "#rrggbb"
width = 3

[watermark]                   # remote host name in the corner of windows
enabled = false
opacity = 0.6

[clipboard]
auto_transfer_limit = "2MB"   # ask before transferring more than this
keep_days = 7                 # how long transferred files are kept
```

## Limitations

- Not suited to video or 3D.
- Folders can't be transferred; compress them first. One transfer is limited to 1 GB.
- X11 programs that only support XIM, such as xterm, can't use the input method.
- Old-style X11 tray icons are not supported.

## How it works

`waypipe` forwards the Wayland protocol but needs a compositor to receive it, which the Mac doesn't have. maypipe is that compositor: it turns each remote window into a Mac window.

```
remote program → waypipe → ssh → waypipe → maypipe → macOS
```

This repository also contains `crates/maypipe-web`, which shows remote programs in a browser instead.

## Credits

maypipe is built on the work of others. Many thanks to:

- [Waypipe](https://gitlab.freedesktop.org/mstoeckl/waypipe) by Manuel Stoeckl, which carries Wayland programs over the network, and [waypipe-darwin](https://github.com/J-x-Z/waypipe-darwin) by J-x-Z, which brings it to macOS
- [Smithay](https://github.com/Smithay/smithay), which the compositor is built with
- [xwayland-satellite](https://github.com/Supreeeme/xwayland-satellite) by Supreeeme, which runs X11 programs
- [objc2](https://github.com/madsmtm/objc2), which connects Rust to macOS

## License

[MIT](LICENSE). waypipe is a separate program under GPLv3. `crates/maypipe-web/static` also contains work derived from waypipe and xkeyboard-config; see the `COPYING` files there.
