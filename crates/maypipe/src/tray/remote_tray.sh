# 在远端执行，逐行回答关于托盘程序的提问，见 tray/mod.rs。整段放在单引号里，不能出现单引号。
# session 进程号：程序是从哪个 maypipe 启动的，不是就回空行。
# icon 名称 目录：图标文件的内容，base64 编码成一行，找不到就回空行。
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
