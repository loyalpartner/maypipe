# maypipe

[中文](README.md) | English

Like waypipe on Linux, maypipe shows Wayland programs from a remote Linux machine as native Mac windows. There is no background service and no main window: one command starts it, and it cleans up when it exits.

![Demo: programs on a remote Linux machine shown as Mac windows](docs/demo-en.webp)

## Install

```bash
brew install libxkbcommon J-x-Z/tap/waypipe-darwin
cargo install --path crates/maypipe
```

The remote machine needs `waypipe`.

## Usage

Apart from `--tray` and `-d`, the arguments are the same as for `waypipe` (write waypipe's own `-d` as `--debug`). You can also put ssh options after the host (`maypipe ssh user@host -p 2222`); with plain waypipe that doesn't get you a shell.

```bash
maypipe ssh user@host                # open a remote shell; graphical programs started in it show up on the Mac
maypipe ssh user@host foot           # start one program directly
maypipe -c zstd ssh -p 2222 user@host firefox
maypipe --xwls ssh user@host xterm   # X11 program; the remote machine needs xwayland-satellite
maypipe --tray ssh user@host wechat  # put the program's tray icon in the Mac menu bar
maypipe -d ssh user@host             # multiplexing: keep the connection and tray in the background for later commands to share
maypipe -d ssh user@host wechat      # same, and start the program in the background without holding the terminal
```

ssh is optional. A remote server can forward waypipe connections with `crates/tunnel`, and the Mac connects with a URL:

```bash
maypipe -c zstd=6 https://token@host
```

The LazyCat app "Remote WeChat Wayland" works this way; see [lazy-wechat-wayland](https://github.com/microlazy-apps/lazy-wechat-wayland).

| Keys | Action |
|---|---|
| Cmd+W | Ask the program to close the current window |
| Cmd+Q | Ask the current program to close all its windows; press again to force-disconnect it. Other programs are not affected |
| Cmd+C / V | Sent as Ctrl+C / V, or Ctrl+Shift+C / V in terminals |
| Cmd+A / X / Z | Sent as Ctrl+A / X / Z (not converted in terminals) |

### Copying and dragging files

- **Mac to remote, by pasting**: copy in Finder, then press Cmd+V in the remote program (a terminal gets the file's remote path). To paste from a context menu instead, press Cmd+V once first so the file is transferred.
- **Remote to Mac, by pasting**: copy in the remote program, then paste in Finder.
- **Mac to remote, by dragging**: drag files from Finder into a remote window. The window comes to the front when you let go, and the files land where you dropped them once the transfer is done. You can do other things in the meantime. The remote program does not react while you are still dragging.
- **Remote to Mac, by dragging**: drag files from the remote program to Finder, and they download into that folder.

Larger files ask first, and a transfer can be cancelled. Progress shows at the top of the window and on the Dock icon, and files are pasted automatically when they arrive. If you are using another window by then, maypipe does not take focus; it leaves a "粘贴" (Paste) button instead. One transfer can total at most 1 GB. If the host asks for an ssh password, connect with `maypipe -d` first. Compress folders before transferring them.

Transferred files stay in `~/.cache/maypipe/files` on the remote machine and `~/Library/Caches/maypipe/files` on the Mac. They are kept for 7 days by default, and expired ones are deleted at the next transfer.

### Windows and icons

The "窗口" (Window) menu in the Mac menu bar can minimize, maximize, full-screen and close the current window. For programs that draw their own title bar (such as GTK ones), right-clicking the title bar opens it too.

One connection can run several programs. Each has its own name and icon in the Dock and Cmd+Tab, and a small pink "m" in the corner marks it as remote. Icons come from the icon theme in use on the remote machine. The first launch of a program takes an extra second or two to fetch its name and icon; later launches use the cache and update it in the background.

### Input methods

Type Chinese and other languages with your Mac's own input method; nothing needs to be installed on the remote machine. To make this work, maypipe removes `GTK_IM_MODULE` and `QT_IM_MODULE(S)` when starting remote programs, unless you choose the remote waypipe yourself with `--remote-bin`.

With `--xwls`, X11 programs can use the Mac input method too. GTK programs need the `ibus` package on the remote machine; Qt programs need nothing extra. Only its client module is used: ibus does not have to be running, and any input method in use on the remote machine is not affected.

### Tray

With `--tray`, a program's tray icon (WeChat's, for example) appears on the right side of the Mac menu bar. Click it to open the window; right-click or Control-click it for the program's own menu. Only programs started from this connection are shown. With a tray available, some programs stay in it after you close their window; quit them from the menu or with Cmd+Q.

This needs systemd on the remote machine and an ssh login without a password prompt. `--tray` also works with a URL connection if the remote server forwards the programs' session bus; in that case, programs that give only an icon name and no image show a little monster instead.

### Sharing one connection

If you often open programs on the same machine, run `maypipe -d ssh user@host` (or `--daemon`) once. After that, the usual `maypipe ssh user@host foot` shares the connection automatically. Add `-d` again to run the program in the background as well; its output is then hidden, so if it fails to start, try again without `-d`.

Sharing makes programs start faster, asks for a password only once, and turns the tray on by default. A maypipe icon stays in the menu bar while the connection is shared. You can disconnect from its menu, which also closes the programs using the connection. One connection can run only a limited number of programs at once (the ssh server's `MaxSessions`, 10 by default, of which the tray uses 2); beyond that, maypipe opens separate connections.

### Keyboard layout and troubleshooting

The keyboard layout follows the Mac (Dvorak and others); set `XKB_DEFAULT_LAYOUT` to override it. Set `MAYPIPE_LOG=debug` when troubleshooting.

Choppy scrolling usually means too little bandwidth. Try `maypipe -c zstd=6 ssh ...` first (the default, lz4, compresses less), then turn on `low_resolution` below if that is not enough.

## Configuration

`~/.config/maypipe/config.toml` (or under `XDG_CONFIG_HOME` if set). The file is optional. Changes apply to programs started afterwards.

```toml
[display]
low_resolution = true   # default false; sends a quarter of the pixels on Retina screens: smoother on slow networks, slightly less sharp text

[scroll]
trackpad_speed = 1   # 0.1 to 10, default 1; trackpad scrolling multiplier, lower it if scrolling feels too fast

# Colored border around windows, to tell them from local ones
[border]
enabled = true       # default false
color = "orange"     # red, orange, yellow, green, cyan, blue, purple, pink (default) or "#rrggbb"
width = 3            # 1 to 20, default 3; drawn over the window's outer edge, the window size does not change

# Show the remote host name in the bottom right corner; falls back to the address given to ssh
[watermark]
enabled = true       # default false
opacity = 0.6        # 0 to 1, default 0.6

[clipboard]
auto_transfer_limit = "2MB"   # default 2MB; copies up to this total size transfer right away, larger ones ask first; "0" always asks
keep_days = 7        # 1 to 365, default 7; how many days transferred files stay in the cache folders on both sides
```

## Limitations

- Input methods need a program that supports Wayland's text-input-v3. X11 programs need an IBus module; those that only support XIM (such as xterm) do not work.
- Frames go through shared memory, which is not suited to video or 3D.
- Tray icons need the StatusNotifierItem protocol; old-style X11 tray icons do not work.
- The clipboard supports text, images and files, but not folders or formatted text.

## How it works

maypipe is a rootless Wayland compositor that runs on the Mac and bridges Wayland windows to macOS. waypipe only forwards the Wayland protocol, so the other end needs a compositor to receive it. The Mac does not have one, and maypipe fills that gap:

```
remote program → waypipe (remote) → ssh or WebSocket → waypipe (Mac) → maypipe → macOS
```

- To the remote program, it is the Wayland server: it manages windows and focus, and composites the layers of a window together.
- It does not manage a whole desktop: each remote window is one Mac window, and macOS handles placement, stacking and final display.
- The rest is translation between the two sides: keyboard, input methods, clipboard, drag and drop, and tray icons.

It speaks only Wayland. xwayland-satellite on the remote machine converts X11 programs to Wayland first.

## Code layout

- `crates/maypipe`: the program on the Mac
- `crates/maypipe-web`: shows remote programs in a browser, with the Wayland server and drawing both in the page. The Mac input method works directly, and the clipboard is shared with the Mac (Cmd+V to paste, Cmd+Shift+V in terminals). Building it needs Node.js
- `crates/tunnel`: forwards several socket connections over one WebSocket, for use without ssh

In `crates/maypipe/src`, scripts and icons sit next to the code that uses them:

```
main.rs          main process: accepts connections, starts waypipe, handles signals, cleans up on exit
display.rs       display process: one per remote program, exits when its connection closes
args.rs          prepares the arguments passed to waypipe
config.rs        reads the config file
i18n.rs          shows text in Chinese or English, following the Mac
dbus.rs          sends and receives D-Bus messages for IBus and the tray

remote/          connecting to the remote machine
  websocket.rs   connects over WebSocket, without ssh
  shared.rs      multiplexing: keeps a shared ssh connection in the background
  app_info.rs    looks up program names, icons (cached) and the host name
  files.rs       transfers files to and from the remote machine

wayland/         Wayland server
  state.rs       Smithay protocol callbacks, frame pacing, keyboard focus
  shm.rs         shared memory bounds checks and copying

mac/             windows, drawing and the Dock
  ui.rs          AppKit views, window delegates, menus; only produces events
  window.rs      maps surfaces to NSWindows, syncs sizes, positions popups
  metal.rs       incremental texture uploads and compositing
  decoration.rs  window border and host name watermark
  notice.rs      notice bar with buttons at the top of a window
  dock.rs        name and icon in the Dock
  icon.rs        resizes icons and adds the badge
  cursor.rs      cursors
  drag.rs        dragging inside remote programs: the icon, and dragging to the same program's other windows
  drag_out.rs    drags files from remote programs to Finder

input/           input and clipboard
  mod.rs         events → Wayland input
  ime.rs         passes keys to the Mac input method first, then sends text or keys
  text_input.rs  text-input-v3 protocol
  ibus.rs        stands in for the remote IBus so X11 programs can use input methods
  keymap.rs      Mac key codes → evdev key codes
  layout.rs      Mac keyboard layout → XKB keymap
  clipboard.rs   text, image and file clipboard
  files.rs       pasting and dropping files: transfer first, then hand over; asks first for large files
  notices.rs     notices and progress for file transfers
  drop.rs        replays the drop where you let go once the files have arrived

tray/            tray
  mod.rs         tray process: receives tray icons on the remote bus
  ui.rs          icons and menus in the menu bar
```

In the display process, protocol state and windows are only accessed on the main thread; background threads only wait for data. AppKit callbacks are always queued first to avoid reentrancy.

## License

MIT, see [LICENSE](LICENSE). The waypipe process started to show windows is a separate program licensed under GPLv3.

Two things in `crates/maypipe-web/static/` relate to other projects:

- `waypipe.ts` is our own code. Its wire format follows the source of [waypipe](https://gitlab.freedesktop.org/mstoeckl/waypipe); most of that format also appears in waypipe's MIT-licensed C version. See `waypipe.COPYING` for the notice.
- `us.xkb` and `dvorak.xkb` were exported from xkeyboard-config with `xkbcli compile-keymap`. See `xkb.COPYING` for the license.
