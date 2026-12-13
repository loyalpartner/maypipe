# 在远端收发文件：sh files.sh upload|sizes|download，数据走标准输入和标准输出。
# 先输出一行 maypipe-files，登录 shell 可能在它之前打印别的内容。然后：
#   upload    输入一行旧文件保留的天数，然后是若干个「大小 文件名\n内容」，全部存好后每行输出一个路径
#   sizes     输入每行一个路径，每行输出一个大小，不是普通文件的输出 -
#   download  输入每行一个路径，输出若干个「大小\n内容」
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
