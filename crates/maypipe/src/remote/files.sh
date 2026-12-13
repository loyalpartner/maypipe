# Sends and receives files on the remote side: sh files.sh upload|sizes|download, with data on
# standard input and output.
# First prints the line maypipe-files, as the login shell may print other things before it. Then:
#   upload    reads a line with the number of days to keep old files, then any number of "size
#             name\ncontent"; once all are stored, prints one path per line
#   sizes     reads one path per line and prints one size per line, or - if it is not a regular file
#   download  reads one path per line and prints any number of "size\ncontent"
set -e
export LC_ALL=C
umask 077
echo maypipe-files
case $1 in
upload)
    dir=${XDG_CACHE_HOME:-$HOME/.cache}/maypipe/files
    mkdir -p "$dir"
    IFS= read -r days
    case $days in '' | 0 | *[!0-9]*) exit 1 ;; esac
    find "$dir" -mindepth 1 -maxdepth 1 -mtime +$((days - 1)) -exec rm -rf {} +
    batch=$(mktemp -d "$dir/XXXXXXXX")
    trap 'rm -rf "$batch"' EXIT
    count=0
    while IFS= read -r header; do
        size=${header%% *}
        name=${header#* }
        case $name in '' | . | .. | */*) exit 1 ;; esac
        count=$((count + 1))
        mkdir "$batch/$count"
        head -c "$size" >"$batch/$count/$name"
        [ "$(wc -c <"$batch/$count/$name")" -eq "$size" ]
        printf '%s\n' "$batch/$count/$name" >>"$batch/paths"
    done
    cat "$batch/paths"
    rm "$batch/paths"
    trap - EXIT
    ;;
sizes)
    while IFS= read -r path; do
        if [ -f "$path" ] && [ -r "$path" ]; then
            echo $(($(wc -c <"$path")))
        else
            echo -
        fi
    done
    ;;
download)
    while IFS= read -r path; do
        size=$(($(wc -c <"$path")))
        echo "$size"
        head -c "$size" "$path"
    done
    ;;
esac
