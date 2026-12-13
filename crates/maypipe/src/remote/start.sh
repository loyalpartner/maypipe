# Runs on the remote side in place of waypipe, with the same arguments: says what is missing, then
# starts waypipe. All of this goes inside single quotes, so it must not contain any. args.rs puts
# these variables in front:
#   chinese  show messages in Chinese
#   check    only look for what is missing, do not start anything
#   ibus     the socket of the IBus service for X11 programs

fail() {
  if [ "$chinese" ]; then echo "maypipe: $2" >&2; else echo "maypipe: $1" >&2; fi
  [ "$ibus" ] && rm -f "$ibus"
  exit 127
}
has() { command -v "$1" > /dev/null 2>&1; }

if ! has waypipe; then
  install="sudo apt install waypipe"
  if has pacman; then install="sudo pacman -S waypipe"
  elif has dnf; then install="sudo dnf install waypipe"
  elif has zypper; then install="sudo zypper install waypipe"
  elif has apk; then install="sudo apk add waypipe"
  elif ! has apt; then install=waypipe
  fi
  fail "waypipe is not installed on the remote machine. Install it there: $install" \
    "远端没有安装 waypipe，请在远端安装: $install"
fi

x11= server= program=
for arg; do
  if [ "$server" ]; then
    [ "$arg" = -- ] && continue
    program=$arg
    break
  fi
  case $arg in --xwls) x11=1 ;; server) server=1 ;; esac
done
if [ "$x11" ]; then
  waypipe --help 2>&1 | grep -q -e --xwls || fail \
    "waypipe on the remote machine is too old for X11 programs (--xwls). Install a newer version there." \
    "远端的 waypipe 版本太旧，不支持 X11 程序（--xwls），请在远端换成新版本。"
  has xwayland-satellite || fail \
    "X11 programs (--xwls) need xwayland-satellite on the remote machine: https://github.com/Supreeeme/xwayland-satellite" \
    "X11 程序（--xwls）需要在远端安装 xwayland-satellite: https://github.com/Supreeeme/xwayland-satellite"
fi
if [ "$program" ] && ! has "$program"; then
  fail "$program was not found on the remote machine." "远端找不到程序 $program。"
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
waypipe "$@"
status=$?
[ "$ibus" ] && rm -f "$ibus" "$address"
[ "$temporary" ] && rm -rf "$temporary"
exit $status
