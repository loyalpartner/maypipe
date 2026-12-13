# Unpacks the archive arriving on standard input, see tools.rs. All of this goes inside single quotes,
# so it must not contain any. $tools is put in front.
set -e
dir=${XDG_CACHE_HOME:-$HOME/.cache}/maypipe
mkdir -p "$dir"
new=$(mktemp -d "$dir/new-tools.XXXXXX")
trap "rm -rf \"$new\"" EXIT
tar xzf - -C "$new"
"$new/waypipe" --version > /dev/null
rm -rf "$dir"/tools-*
mv "$new" "$dir/$tools"
