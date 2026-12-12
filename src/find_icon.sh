# 在远端执行：sh -s -- <app_id>，把该程序的图标文件内容写到标准输出。
# 找不到时没有任何输出。
id=$1
dirs="${XDG_DATA_HOME:-$HOME/.local/share}:$HOME/.local/share/flatpak/exports/share:/var/lib/flatpak/exports/share:${XDG_DATA_DIRS:-/usr/local/share:/usr/share}"
IFS=:

desktop=
for d in $dirs; do
    if [ -f "$d/applications/$id.desktop" ]; then
        desktop=$d/applications/$id.desktop
    else
        desktop=$(grep -lisx "StartupWMClass=$id" "$d"/applications/*.desktop | head -n 1)
    fi
    [ -n "$desktop" ] && break
done

icon=
[ -n "$desktop" ] && icon=$(sed -n 's/^Icon=//p' "$desktop" | head -n 1)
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
