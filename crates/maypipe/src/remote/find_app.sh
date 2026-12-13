# Runs on the remote side: sh -s -- <app_id>. Prints the program's name on the first line, followed
# by the raw content of its icon file; whatever is not found is left empty.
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

# Searches as the icon theme standard says: first the theme in use and those it inherits from, then
# hicolor, then pixmaps.
# Themes that have been set, in order of preference: the desktop environment's, GTK's, KDE's.
themes() {
    gsettings get org.gnome.desktop.interface icon-theme | tr -d "'"
    config=${XDG_CONFIG_HOME:-$HOME/.config}
    sed -n 's/^gtk-icon-theme-name *= *//p' "$config/gtk-3.0/settings.ini" "$config/gtk-4.0/settings.ini"
    sed -n '/^\[Icons\]/,/^$/s/^Theme=//p' "$config/kdeglobals"
}

# Prints the path of the largest icon in theme $1. scalable counts as 512, and PNG wins ties.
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

# Goes through inherited themes before moving on to the next, and never visits a theme twice.
search_theme() {
    case ":$seen:" in *":$1:"*) return ;; esac # empty theme names return here too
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

# Generic names (such as system-file-manager) only exist in themes. If the current theme lacks one,
# another theme's is better than nothing.
for theme in $themes Adwaita AdwaitaLegacy breeze Papirus elementary; do
    search_theme "$theme"
done
