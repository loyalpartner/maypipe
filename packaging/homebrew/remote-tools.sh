#!/bin/bash
# Builds the programs maypipe sends to remote machines: static Linux builds of waypipe,
# xwayland-satellite and maypipe-relay, which run on any distribution. Needs Docker.
#
# remote-tools.sh WAYPIPE SATELLITE OUTPUT: the first two source directories, and where to put
# linux-ARCH.tar.gz and the licenses of the libraries from Debian.
set -euo pipefail

repository=$(cd "$(dirname "$0")/../.." && pwd)
mkdir -p "$3"
docker run --rm -i --platform linux/arm64 \
    -v "$1:/waypipe:ro" -v "$2:/satellite:ro" -v "$repository:/maypipe:ro" -v "$3:/output" \
    rust:1-slim-trixie bash -s <<'END'
set -euo pipefail
libraries=(liblz4-dev libzstd-dev libxcb1-dev libxcb-cursor-dev libxcb-composite0-dev libxcb-randr0-dev
    libxcb-res0-dev libxcb-render0-dev libxcb-render-util0-dev libxcb-image0-dev libxcb-shm0-dev
    libxcb-util-dev libxau-dev libxdmcp-dev libbsd-dev libmd-dev)
dpkg --add-architecture amd64
apt-get update -qq
apt-get install -y -qq --no-install-recommends bindgen libclang-dev pkg-config gcc libc6-dev \
    gcc-x86-64-linux-gnu libc6-dev-amd64-cross "${libraries[@]}" "${libraries[@]/%/:amd64}" > /dev/null
rustup target add x86_64-unknown-linux-gnu
# Some crates insist on shared libraries if there are any.
rm /usr/lib/*-linux-gnu/lib{xcb,X}*.so

cp -r /waypipe /satellite /root
export CARGO_PROFILE_RELEASE_DEBUG=false CARGO_PROFILE_RELEASE_STRIP=true CARGO_PROFILE_RELEASE_LTO=thin
export CARGO_TARGET_DIR=/root/target PKG_CONFIG_ALLOW_CROSS=1
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=x86_64-linux-gnu-gcc
static="-C target-feature=+crt-static"
xcb=-lxcb-cursor,-lxcb-render-util,-lxcb-render,-lxcb-image,-lxcb-util,-lxcb-shm,-lxcb,-lXau,-lXdmcp,-lbsd,-lmd,-lc
for arch in aarch64 x86_64; do
    target=$arch-unknown-linux-gnu
    export PKG_CONFIG_PATH=/usr/lib/$arch-linux-gnu/pkgconfig
    (cd /root/waypipe && RUSTFLAGS=$static \
        cargo build --release --locked --no-default-features --features lz4,zstd --bin waypipe --target $target)
    (cd /root/satellite && RUSTFLAGS="$static -C link-args=-Wl,--start-group,$xcb,--end-group" \
        cargo build --release --locked --bin xwayland-satellite --target $target)
    (cd /maypipe && RUSTFLAGS=$static cargo build --release --locked -p maypipe-relay --target $target)
    cd /root/target/$target/release
    for program in waypipe xwayland-satellite maypipe-relay; do
        if readelf -d $program | grep NEEDED; then
            echo "$program for $arch is not static" >&2
            exit 1
        fi
    done
    tar czf /output/linux-$arch.tar.gz --owner=0 --group=0 waypipe xwayland-satellite maypipe-relay
done
for package in libc6-dev "${libraries[@]}"; do
    printf '\n==== %s (Debian) ====\n' "$package"
    cat /usr/share/doc/$package/copyright
done > /output/licenses
END
