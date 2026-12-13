# Runs on the remote side and answers questions about tray programs line by line, see tray/mod.rs.
# All of this goes inside single quotes, so it must not contain any.
# session PID: which maypipe the program was started from, or an empty line if none.
# icon NAME DIRECTORY: the content of the icon file as one line of base64, or an empty line if not
# found.
find_icon() {
    case $1 in
        "") return ;;
        /*) [ -f "$1" ] && echo "$1"; return ;;
    esac
    data="${XDG_DATA_HOME:-$HOME/.local/share}:$HOME/.local/share/flatpak/exports/share:/var/lib/flatpak/exports/share:${XDG_DATA_DIRS:-/usr/local/share:/usr/share}"
    IFS=:
    for dir in $2 $data; do
        for size in 48x48 64x64 scalable 32x32 24x24 22x22 16x16 symbolic .; do
            for theme in "" icons/hicolor/ icons/Adwaita/ icons/breeze/; do
                for kind in "" /apps /status /panel; do
                    for ext in png svg; do
                        file=$dir/$theme$size$kind/$1.$ext
                        [ -f "$file" ] && { echo "$file"; return; }
                    done
                done
            done
        done
    done
}
while IFS= read -r line; do
    request=${line%% *}
    line=${line#* }
    case $request in
        session) tr "\0" "\n" 2> /dev/null < "/proc/$line/environ" | sed -n "s/^MAYPIPE_SESSION=//p" | head -n 1 | tr -d "\n" ;;
        icon) file=$(find_icon "${line%% *}" "${line#* }"); [ -n "$file" ] && base64 < "$file" | tr -d "\n" ;;
    esac
    echo
done
