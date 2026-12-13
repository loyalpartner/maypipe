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

# 按图标主题的标准找：先是远端正在用的主题和它继承的，再是 hicolor，然后是 pixmaps。
# 设置过的主题，前面的优先：桌面环境的设置，GTK 的，KDE 的。
themes() {
    gsettings get org.gnome.desktop.interface icon-theme | tr -d "'"
    config=${XDG_CONFIG_HOME:-$HOME/.config}
    sed -n 's/^gtk-icon-theme-name *= *//p' "$config/gtk-3.0/settings.ini" "$config/gtk-4.0/settings.ini"
    sed -n '/^\[Icons\]/,/^$/s/^Theme=//p' "$config/kdeglobals"
}

# 输出主题 $1 里最大的图标的路径。scalable 当作 512，一样大时 PNG 优先。
largest_icon() {
    for base in "$HOME/.icons" $icon_dirs; do
        [ -d "$base/$1" ] && find -L "$base/$1" -type f \( -name "$icon.png" -o -name "$icon.svg" \)
    done | awk -v best=-1 '
        {
            dir = $0
            sub(/.*\/\.?icons\/[^\/]*\//, "", dir)
            sub(/[^\/]*$/, "", dir)
            size = dir ~ /scalable/ ? 512 : 0
            count = split(dir, numbers, /[^0-9]+/)
            for (i = 1; i <= count; i++) if (numbers[i] + 0 > size) size = numbers[i] + 0
            score = size * 2 + ($0 ~ /png$/)
            if (score > best) { best = score; path = $0 }
        }
        END { if (path) print path }'
}

# 先深入继承的主题，再看下一个；看过的不再看。
search_theme() {
    case ":$seen:" in *":$1:"*) return ;; esac # 空的主题名也在这里返回
    seen=$seen:$1
    found=$(largest_icon "$1")
    [ -n "$found" ] && { cat "$found"; exit; }
    for parent in $(for base in "$HOME/.icons" $icon_dirs; do
        sed -n 's/^Inherits *= *//p' "$base/$1/index.theme"
    done | tr -d ' ' | tr ',\n' '::'); do
        [ "$parent" != hicolor ] && search_theme "$parent"
    done
}

icon_dirs=
for d in $dirs; do icon_dirs=$icon_dirs${icon_dirs:+:}$d/icons; done
seen=:
themes=$(themes | tr '\n' ':')
search_theme "${themes%%:*}"
search_theme hicolor

for d in $dirs; do
    for ext in png svg; do
        f=$d/pixmaps/$icon.$ext
        [ -f "$f" ] && { cat "$f"; exit; }
    done
done

# 通用名称（如 system-file-manager）只有主题里有。当前主题没有的话，别的主题的也比没有好。
for theme in $themes Adwaita AdwaitaLegacy breeze Papirus elementary; do
    search_theme "$theme"
done
