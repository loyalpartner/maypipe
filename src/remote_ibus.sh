# 在远端启动 waypipe，让程序用 $0 这个 socket 输入，见 args.rs。整段放在单引号里，不能出现单引号。
# Qt 只认地址文件，并检查其中的进程是否还在。文件放在本人才能写的目录，免得别人抢先建一个。
# GTK、Qt 的 Wayland 程序仍优先用 Wayland 协议；Qt 6.7 之前不认 QT_IM_MODULES，一律用 IBus。
address="${XDG_RUNTIME_DIR:-$HOME}/${0##*/}-address"
printf "IBUS_ADDRESS=unix:path=%s\nIBUS_DAEMON_PID=%s\n" "$0" $$ > "$address"
trap : HUP INT TERM
GTK_IM_MODULE=wayland:ibus QT_IM_MODULES="wayland;ibus" QT_IM_MODULE=ibus \
  IBUS_ADDRESS="unix:path=$0" IBUS_ADDRESS_FILE="$address" waypipe "$@"
status=$?
rm -f "$0" "$address"
exit $status
