#!/bin/bash
# 编译发布用的 bottle，并更新 Formula/maypipe.rb 里的版本和校验值。结果在 target/dist/。
#
# 做成 bottle，是因为没有它时 Homebrew 按源码安装处理，会要求装有最新的命令行开发工具。
# 把 waypipe 一起打包：Homebrew 不会自动信任别的第三方仓库里的依赖，做不到一条命令装好。
#
# 发布（仓库要先公开，Homebrew 才能下载）：
# 1. 改 crates/maypipe/Cargo.toml 的版本号，运行本脚本
# 2. 把压缩包传到本仓库的 Release，标签为 v版本号
# 3. 提交并推送 Formula/maypipe.rb
#
# 用户安装：
#   brew tap loyalpartner/maypipe https://github.com/loyalpartner/maypipe
#   brew install loyalpartner/maypipe/maypipe
set -euo pipefail
cd "$(dirname "$0")/../.."

if [[ $(uname -m) != arm64 ]]; then
    echo "只能在 Apple 芯片的 Mac 上打包" >&2
    exit 1
fi

# 0.11.2 加上退出码修复（J-x-Z/waypipe-darwin#3），合并后换回上游。
WAYPIPE_REPO=loyalpartner/waypipe-darwin
WAYPIPE_COMMIT=45251c59937078f71bceca99ca280bee9d66e28d

version=$(sed -n 's/^version = "\(.*\)"/\1/p' crates/maypipe/Cargo.toml)
# 文件名里的 sonoma 就是 macOS 14，表示它和更新的系统都能装。
export MACOSX_DEPLOYMENT_TARGET=14.0
bottle=target/dist/maypipe-$version.arm64_sonoma.bottle.tar.gz
formula=Formula/maypipe.rb
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

curl -fsSL "https://github.com/$WAYPIPE_REPO/archive/$WAYPIPE_COMMIT.tar.gz" | tar xz -C "$work"
waypipe=$work/waypipe-darwin-$WAYPIPE_COMMIT

# 程序里不留本机的路径。
export RUSTFLAGS="--remap-path-prefix=$HOME=/build --remap-path-prefix=$work=/build"
export CARGO_TARGET_DIR=$PWD/target/dist-build RUSTC_WRAPPER=
PKG_CONFIG_PATH=$(brew --prefix lz4)/lib/pkgconfig:$(brew --prefix zstd)/lib/pkgconfig
export PKG_CONFIG_PATH
# Rust 自带的 strip 偶尔生成没对齐的文件，系统会拒绝加载，所以后面改用系统的。
export CARGO_PROFILE_RELEASE_STRIP=false CARGO_PROFILE_RELEASE_DEBUG=false
cargo build --release --locked -p maypipe
(cd "$waypipe" &&
    cargo build --release --locked --no-default-features --features lz4,zstd)

# 用到的开源库要求分发时附上许可证。
licenses() {
    cargo metadata --format-version 1 --locked --filter-platform aarch64-apple-darwin |
        jq -r '.packages[] | select(.source) | "\(.name) \(.version)（\(.license // "见下")）\t\(.manifest_path)"' |
        while IFS=$'\t' read -r package manifest; do
            printf '\n==== %s ====\n' "$package"
            find "$(dirname "$manifest")" -maxdepth 1 -type f \
                \( -iname 'license*' -o -iname 'copying*' -o -iname 'notice*' \) -exec cat {} +
        done
}

# 目录结构和安装后的 Cellar 一致。
keg=$work/bottle/maypipe/$version
mkdir -p "$keg"/{bin,libexec} target/dist
cp "$CARGO_TARGET_DIR/release/"{maypipe,waypipe} "$keg/libexec/"
strip "$keg/libexec/"{maypipe,waypipe}
"$keg/libexec/maypipe" --version
"$keg/libexec/waypipe" --version
cp LICENSE "$waypipe/LICENSE.GPLv3" "$keg/"
{ licenses; (cd "$waypipe" && licenses); } > "$keg/THIRD-PARTY-LICENSES"
echo "waypipe 的源码: https://github.com/$WAYPIPE_REPO/tree/$WAYPIPE_COMMIT" > "$keg/WAYPIPE-SOURCE"
# 用自带的 waypipe，不影响用户自己装的；仍可用同名环境变量换掉。
cat > "$keg/bin/maypipe" <<'END'
#!/bin/bash
libexec=/opt/homebrew/opt/maypipe/libexec
export MAYPIPE_WAYPIPE="${MAYPIPE_WAYPIPE:-$libexec/waypipe}"
exec "$libexec/maypipe" "$@"
END
chmod 755 "$keg/bin/maypipe"
if grep -rqF "$HOME" "$keg"; then
    echo "压缩包里有本机路径 $HOME" >&2
    exit 1
fi

COPYFILE_DISABLE=1 tar czf "$bottle" --no-xattrs --uname root --gname wheel -C "$work/bottle" maypipe
sha=$(shasum -a 256 "$bottle" | cut -d' ' -f1)
sed -i '' -e "s/maypipe-[0-9.]*[0-9]/maypipe-$version/; s|/v[0-9.]*[0-9]|/v$version|" -e "/sha256/s/\"[0-9a-f]*\"/\"$sha\"/" "$formula"
echo "$bottle  $sha"
