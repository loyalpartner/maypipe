# Runs on the remote side in place of waypipe, with the same arguments: says what is missing, then
# starts waypipe. args.rs puts these variables in front:
#   chinese  show messages in Chinese
#   check    only look for what is missing, do not start anything
#   ibus     the socket of the IBus service for X11 programs
#   tools    the name of the directory with the programs maypipe sends here, see tools.rs
#   x86_64, aarch64
#            the status to exit with to have them sent for that architecture

stop() {
  [ "$ibus" ] && rm -f "$ibus"
  exit "$1"
}
fail() {
  if [ "$chinese" ]; then echo "maypipe: $2" >&2; else echo "maypipe: $1" >&2; fi
  stop 127
}
has() { command -v "$1" > /dev/null 2>&1; }

x11= socket= server= program= previous=
for arg; do
  if [ "$server" ]; then
    [ "$arg" = -- ] && continue
    program=$arg
    break
  fi
  case $arg in --xwls) x11=1 ;; server) server=1 ;; esac
  [ "$previous" = --socket ] && socket=$arg
  previous=$arg
done
if [ "$socket" ] && ! [ -S "$socket" ]; then
  fail "the ssh server does not allow forwarding. Set AllowTcpForwarding yes in its sshd_config." \
    "远端的 ssh 服务禁止转发，请在它的 sshd_config 里设置 AllowTcpForwarding yes。"
fi
if [ "$program" ] && ! has "$program"; then
  fail "$program was not found on the remote machine." "远端找不到程序 $program。"
fi

tools=${XDG_CACHE_HOME:-$HOME/.cache}/maypipe/$tools-$(uname -m)
if [ "$x11" ] && ! has xwayland-satellite; then
  # one installed here may know where to find Xwayland by itself
  has Xwayland || fail \
    "X11 programs (--xwls) need Xwayland, which is not installed on the remote machine." \
    "X11 程序（--xwls）需要 Xwayland，远端没有安装。"
  PATH=$PATH:$tools
fi

# Prefer our own waypipe, which sends much less while scrolling, to one installed here.
if [ -x "$tools/waypipe" ]; then
  waypipe=$tools/waypipe
  touch "$tools" # still in use, see receive_tools.sh
else
  case $(uname -sm) in
    "Linux x86_64") [ "$x86_64" ] && stop "$x86_64" ;;
    "Linux aarch64") [ "$aarch64" ] && stop "$aarch64" ;;
  esac
  waypipe=waypipe missing=
  # old versions cannot run X11 programs
  if ! has waypipe || { [ "$x11" ] && ! waypipe --help 2>&1 | grep -q -e --xwls; }; then
    missing=waypipe
  elif [ "$x11" ] && ! has xwayland-satellite; then
    missing=xwayland-satellite
  fi
  [ "$missing" ] && fail \
    "the remote machine has no suitable $missing, and maypipe could not provide one for $(uname -sm)." \
    "远端没有可用的 $missing，maypipe 也没能提供适合 $(uname -sm) 的版本。"
fi
[ "$check" ] && exit

# Wayland sockets go in this directory. Containers and systems without systemd often have none.
temporary=
if ! [ -d "$XDG_RUNTIME_DIR" ]; then
  XDG_RUNTIME_DIR=/run/user/$(id -u)
  if ! [ -w "$XDG_RUNTIME_DIR" ]; then
    temporary=$(mktemp -d) || exit
    XDG_RUNTIME_DIR=$temporary
  fi
  export XDG_RUNTIME_DIR
fi

unset GTK_IM_MODULE QT_IM_MODULE QT_IM_MODULES
address=
if [ "$ibus" ]; then
  # Qt only looks at the address file and checks that the process in it is alive. The file goes in
  # a directory only the user can write to, so that nobody else can create it first.
  # GTK and Qt programs on Wayland still prefer the Wayland protocol; Qt before 6.7 does not know
  # QT_IM_MODULES and always uses IBus.
  address="$XDG_RUNTIME_DIR/${ibus##*/}-address"
  printf "IBUS_ADDRESS=unix:path=%s\nIBUS_DAEMON_PID=%s\n" "$ibus" $$ > "$address"
  export GTK_IM_MODULE=wayland:ibus QT_IM_MODULES="wayland;ibus" QT_IM_MODULE=ibus \
    IBUS_ADDRESS="unix:path=$ibus" IBUS_ADDRESS_FILE="$address"
fi
trap : HUP INT TERM
"$waypipe" "$@"
status=$?
# the program must not be mistaken for a request to send the tools
case $status in "$x86_64" | "$aarch64") status=1 ;; esac
[ "$ibus" ] && rm -f "$ibus" "$address"
[ "$temporary" ] && rm -rf "$temporary"
exit $status
