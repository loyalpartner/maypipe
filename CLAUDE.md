# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

maypipe is a rootless Wayland compositor for macOS: it shows programs from a remote Linux machine as native Mac windows, using an external `waypipe` (from waypipe-darwin) for transport. See `README.md` for usage.

## Commands

```bash
brew install libxkbcommon J-x-Z/tap/waypipe-darwin   # prerequisites; crates/maypipe-web also needs Node.js

cargo run -p maypipe -- ssh user@host foot           # MAYPIPE_LOG=debug for logs
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo test -p maypipe languages                      # tests whose name contains "languages"
```

In `crates/maypipe-web` (the page; `build.rs` runs npm and bundles it into the binary):

```bash
node node_modules/typescript/bin/tsc --noEmit
node --test test/*.test.mjs
node --test --test-name-pattern='part of the name' test/compositor.test.mjs
```

`static/protocol.ts` is generated; change `protocol/generate.py` and rerun it instead (the command is in its docstring). `packaging/homebrew/build.sh` builds the release bottle, which bundles a pinned waypipe for the Mac and static Linux builds that `remote/tools.rs` sends to remote machines (needs Docker), and rewrites the checksums in `Formula/maypipe.rb`.

## Crates

- `crates/maypipe`: the Mac program.
- `crates/maypipe-web`: shows remote programs in a browser. The Wayland compositor is TypeScript in `static/`; the Rust server runs waypipe, keeps the pictures, and sends only changed parts (lossless or H.264). `maypipe-web attach DIR` shows what `crates/maypipe-relay` keeps. It is also a library, used by a server in another repository.
- `crates/ibus`: poses as the IBus input method to remote programs, for both of the above.
- `crates/maypipe-relay`: keeps remote programs running while no display is connected. It sits between `waypipe server` and the connection to `waypipe client`, follows the programs' windows, and creates them again under the same object numbers on the next display. `maypipe relay` uses it over ssh: `start.sh` runs its commands (`keep.rs`), and `remote/relay.rs` is the Mac's side.
- `crates/tunnel`: carries several unix sockets over one resumable message stream (yamux over WebSocket), used by `maypipe https://TOKEN@HOST`. The server end lives in another repository, so changes to its protocol, or to the order of sockets in `remote/websocket.rs`, must be coordinated with it.

## How crates/maypipe works

**Processes.** One binary plays several roles, chosen by a hidden first argument in `main.rs`:

- The main process prepares the arguments, starts waypipe and accepts its Wayland connections.
- Each connection, meaning one remote program, goes to its own display process (`display.rs`). macOS only gives separate Dock icons to separate processes. It runs from a copy of the binary in the session directory so that it can be renamed after the program.
- The tray process (`tray/`) joins the remote session bus. `maypipe -d` (`remote/shared.rs`) keeps a shared ssh connection and the tray in the background.

Processes communicate through the session directory: sockets, plus files that display processes watch for appearance and disconnection.

**Event flow in a display process.** Protocol state (`App` in `wayland/state.rs`) and windows are only touched on the main thread. AppKit callbacks never use `App` directly: they call `ui::post(Event)`, and `ui::pump` dispatches Wayland clients and then queued events. AppKit can call back synchronously while `App` is borrowed, in which case the event waits for the next round. Background threads do blocking work and post their result back through the main queue.

**Startup order.** The process name is read once, when the process registers with the system. `NSScreen` and the keyboard layout functions also trigger that, so nothing may use them before `start_app_kit` in `mac/dock.rs` has renamed the process.

**Input methods.** Keys go to the Mac's input method first (`input/ime.rs`), which decides between sending text and sending a key. Text reaches programs through our own text-input-v3 implementation (`input/text_input.rs`), or for X11 programs through a fake IBus service in the main process (`crates/ibus`). Input method focus must be sent before keyboard focus, because Chrome depends on it.

**Files.** Files are transferred over a separate connection by a shell script run on the remote side (`remote/files.rs`, `files.sh`), and only then pasted or dropped for the user (`input/files.rs`, `input/drop.rs`). Never take focus to finish a paste; leave a button in the notice instead.

**Remote scripts.** Scripts run on the remote machine go through `args::inline_script`, which makes them safe for any login shell. `remote/start.sh` runs first: it checks what is missing, then starts waypipe. If our own waypipe is not there yet, `remote/tools.rs` sends it and starts over.

## Conventions

- Comments, logs, test names and commit messages are in English. Text shown to the user needs both English and Chinese: `pick` and `tr!` from `i18n.rs` in the Mac program, `tr` from `static/i18n.ts` in the page.
- Commits use `type(scope): summary`, optionally with a few `- ` bullets, at most 10 lines in total, and no attribution trailers.
- Update `README.md` and `README.zh-CN.md` together.
- maypipe runs on Macs with Dvorak and other layouts, so shortcuts go by character, not by key position.
- Code specific to LazyCat lives in a separate repository and does not belong here.
