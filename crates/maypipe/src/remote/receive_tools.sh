# Unpacks the archive arriving on standard input, see tools.rs. $tools is put in front.
set -e
dir=${XDG_CACHE_HOME:-$HOME/.cache}/maypipe
mkdir -p "$dir"
new=$(mktemp -d "$dir/new-tools.XXXXXX")
trap 'rm -rf "$new"' EXIT
tar xzf - -C "$new"
"$new/waypipe" --version > /dev/null
tools=$dir/$tools-$(uname -m)
rm -rf "$tools"
mv "$new" "$tools"
# remove versions that have not been used for a month; start.sh updates the time
find "$dir" -maxdepth 1 -name 'tools-*' -mtime +30 -exec rm -rf {} +
