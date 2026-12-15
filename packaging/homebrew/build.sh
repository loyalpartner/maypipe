#!/bin/bash
# Builds the bottle for a release and updates the version and checksum in Formula/maypipe.rb. The
# result goes to target/dist/.
#
# It has to be a bottle: without one, Homebrew treats this as building from source and requires
# up-to-date command line developer tools.
# waypipe is bundled because Homebrew does not automatically trust dependencies in other third-party
# taps, so one command would not be enough to install everything.
#
# To release (the repository must be public for Homebrew to download from it):
# 1. Change the version in crates/maypipe/Cargo.toml and run this script
# 2. Upload the archive to a Release of this repository, tagged v plus the version
# 3. Commit and push Formula/maypipe.rb
#
# To install:
#   brew tap loyalpartner/maypipe https://github.com/loyalpartner/maypipe
#   brew install loyalpartner/maypipe/maypipe
set -euo pipefail
cd "$(dirname "$0")/../.."

if [[ $(uname -m) != arm64 ]]; then
    echo "Packaging only works on Macs with Apple silicon" >&2
    exit 1
fi

# v0.11.3-darwin.1 of J-x-Z/waypipe-darwin, plus moving scrolled content instead of sending it again
WAYPIPE_REPO=loyalpartner/waypipe-darwin
WAYPIPE_COMMIT=0594e957aeaf332242c16caefec95e1162531bce

# The static Linux builds of these two and of maypipe-relay are sent to remote machines.
SATELLITE_REPO=Supreeeme/xwayland-satellite
SATELLITE_COMMIT=b83eab900644e4c7c77982ce3d44cb490f0c5e1d # v0.8.3

# Remote machines get the archive again when this changes. Also change it if they are built
# differently from the same source.
relay=$(git rev-parse HEAD:crates/maypipe-relay HEAD:crates/ibus HEAD:Cargo.lock | shasum | cut -c1-7)
export MAYPIPE_TOOLS=tools-${WAYPIPE_COMMIT:0:7}-${SATELLITE_COMMIT:0:7}-${relay:0:7}

version=$(sed -n 's/^version = "\(.*\)"/\1/p' crates/maypipe/Cargo.toml)
# sonoma in the file name is macOS 14, meaning it installs on that and anything newer.
export MACOSX_DEPLOYMENT_TARGET=14.0
bottle=target/dist/maypipe-$version.arm64_sonoma.bottle.tar.gz
formula=Formula/maypipe.rb
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

curl -fsSL "https://github.com/$WAYPIPE_REPO/archive/$WAYPIPE_COMMIT.tar.gz" | tar xz -C "$work"
waypipe=$work/waypipe-darwin-$WAYPIPE_COMMIT
curl -fsSL "https://github.com/$SATELLITE_REPO/archive/$SATELLITE_COMMIT.tar.gz" | tar xz -C "$work"
satellite=$work/xwayland-satellite-$SATELLITE_COMMIT
packaging/homebrew/remote-tools.sh "$waypipe" "$satellite" "$work/remote-tools"

# Keep local paths out of the binaries.
export RUSTFLAGS="--remap-path-prefix=$HOME=/build --remap-path-prefix=$work=/build"
export CARGO_TARGET_DIR=$PWD/target/dist-build RUSTC_WRAPPER=
PKG_CONFIG_PATH=$(brew --prefix lz4)/lib/pkgconfig:$(brew --prefix zstd)/lib/pkgconfig
export PKG_CONFIG_PATH
# Rust's own strip occasionally produces misaligned files that the system refuses to load, so the
# system's is used further down.
export CARGO_PROFILE_RELEASE_STRIP=false CARGO_PROFILE_RELEASE_DEBUG=false
cargo build --release --locked -p maypipe
(cd "$waypipe" &&
    cargo build --release --locked --no-default-features --features lz4,zstd)

# The open source libraries used require their licenses to be distributed along.
mit=$PWD/LICENSE
licenses() {
    cargo metadata --format-version 1 --locked --filter-platform "$1" |
        jq -r '.packages[] | select(.source) | "\(.name) \(.version) (\(.license // "see below"))\t\(.manifest_path)\t\(.repository // "https://crates.io/crates/\(.name)")\t\(.authors | join(", "))"' |
        while IFS=$'\t' read -r package manifest repository authors; do
            printf '\n==== %s ====\n' "$package"
            files=$(find "$(dirname "$manifest")" -maxdepth 1 -type f \
                \( -iname 'license*' -o -iname 'copying*' -o -iname 'notice*' \))
            if [[ $files ]]; then
                tr '\n' '\0' <<< "$files" | xargs -0 cat
                continue
            fi
            # Some libraries are published without the file.
            printf '%s\nCopyright (c) %s\n' "$repository" "${authors:-the authors of ${package%% *}}"
            case $package in
            *MIT*) sed '1,/^Copyright/d' "$mit" ;;
            *Apache-2.0*) curl -fsSL https://www.apache.org/licenses/LICENSE-2.0.txt ;;
            *)
                echo "There is no license text for $package" >&2
                return 1
                ;;
            esac
        done
}

# The directory structure matches the installed Cellar.
keg=$work/bottle/maypipe/$version
mkdir -p "$keg"/{bin,libexec} target/dist
cp "$CARGO_TARGET_DIR/release/"{maypipe,waypipe} "$keg/libexec/"
strip "$keg/libexec/"{maypipe,waypipe}
"$keg/libexec/maypipe" --version
"$keg/libexec/waypipe" --version
cp LICENSE "$waypipe/LICENSE.GPLv3" "$keg/"
cp "$satellite/LICENSE" "$keg/LICENSE.MPLv2"
cp "$work/remote-tools/"linux-*.tar.gz "$keg/libexec/"
{
    licenses aarch64-apple-darwin
    (cd "$waypipe" && licenses aarch64-apple-darwin)
    licenses aarch64-unknown-linux-gnu
    (cd "$satellite" && licenses aarch64-unknown-linux-gnu)
    cat "$work/remote-tools/licenses"
} > "$keg/THIRD-PARTY-LICENSES"
cat > "$keg/SOURCES" <<END
waypipe: https://github.com/$WAYPIPE_REPO/tree/$WAYPIPE_COMMIT
xwayland-satellite: https://github.com/$SATELLITE_REPO/tree/$SATELLITE_COMMIT
waypipe is https://github.com/J-x-Z/waypipe-darwin, modified on 2026-12-13 to scroll faster;
xwayland-satellite is unmodified. Both are built by https://github.com/loyalpartner/maypipe/tree/main/packaging/homebrew
END
# Uses the bundled waypipe without affecting one the user installed; the environment variable of the
# same name still overrides it.
cat > "$keg/bin/maypipe" <<'END'
#!/bin/bash
libexec=/opt/homebrew/opt/maypipe/libexec
export MAYPIPE_WAYPIPE="${MAYPIPE_WAYPIPE:-$libexec/waypipe}"
exec "$libexec/maypipe" "$@"
END
chmod 755 "$keg/bin/maypipe"
if grep -rqF "$HOME" "$keg"; then
    echo "The archive contains the local path $HOME" >&2
    exit 1
fi

COPYFILE_DISABLE=1 tar czf "$bottle" --no-xattrs --uname root --gname wheel -C "$work/bottle" maypipe
sha=$(shasum -a 256 "$bottle" | cut -d' ' -f1)
sed -i '' -e "s/maypipe-[0-9.]*[0-9]/maypipe-$version/; s|/v[0-9.]*[0-9]|/v$version|" -e "/sha256/s/\"[0-9a-f]*\"/\"$sha\"/" "$formula"
echo "$bottle  $sha"
