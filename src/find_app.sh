# 在远端执行：sh -s -- <app_id>。输出第一行是程序名，其后是图标文件的原始内容；找不到的部分留空。
id=$1
dirs="${XDG_DATA_HOME:-$HOME/.local/share}:$HOME/.local/share/flatpak/exports/share:/var/lib/flatpak/exports/share:${XDG_DATA_DIRS:-/usr/local/share:/usr/share}"
IFS=:

desktop=
for d in $dirs; do
    if [ -f "$d/applications/$id.desktop" ]; then
        desktop=$d/applications/$id.desktop
    else
        desktop=$(grep -lisxF "StartupWMClass=$id" "$d"/applications/*.desktop | head -n 1)
    fi
    [ -n "$desktop" ] && break
done

name=
icon=
if [ -n "$desktop" ]; then
    name=$(sed -n 's/^Name=//p' "$desktop" | head -n 1)
    icon=$(sed -n 's/^Icon=//p' "$desktop" | head -n 1)
fi
printf '%s\n' "$name"
icon=${icon:-$id}
case $icon in
    /*) cat "$icon"; exit ;;
esac

for d in $dirs; do
    for size in 512x512 256x256 scalable 192x192 128x128 96x96 64x64 48x48; do
        for ext in png svg; do
            f=$d/icons/hicolor/$size/apps/$icon.$ext
            [ -f "$f" ] && { cat "$f"; exit; }
        done
    done
    for ext in png svg; do
        f=$d/pixmaps/$icon.$ext
        [ -f "$f" ] && { cat "$f"; exit; }
    done
done
