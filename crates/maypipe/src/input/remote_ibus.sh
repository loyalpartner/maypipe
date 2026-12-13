# Starts waypipe on the remote side and has programs take input from socket $0, see args.rs. All of
# this goes inside single quotes, so it must not contain any.
# Qt only looks at the address file and checks that the process in it is alive. The file goes in a
# directory only the user can write to, so that nobody else can create it first.
# GTK and Qt programs on Wayland still prefer the Wayland protocol; Qt before 6.7 does not know
# QT_IM_MODULES and always uses IBus.
address="${XDG_RUNTIME_DIR:-$HOME}/${0##*/}-address"
printf "IBUS_ADDRESS=unix:path=%s\nIBUS_DAEMON_PID=%s\n" "$0" $$ > "$address"
trap : HUP INT TERM
GTK_IM_MODULE=wayland:ibus QT_IM_MODULES="wayland;ibus" QT_IM_MODULE=ibus \
  IBUS_ADDRESS="unix:path=$0" IBUS_ADDRESS_FILE="$address" waypipe "$@"
status=$?
rm -f "$0" "$address"
exit $status
