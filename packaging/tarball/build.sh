#!/bin/sh
# Builds the release tarball for distributions without a .deb or .rpm, from a
# release build. Run it from the repository's top directory:
#
#   cargo build --release --locked
#   packaging/tarball/build.sh OUTDIR
#
# It writes OUTDIR/nuroum-c40-<version>-x86_64-linux.tar.gz, holding one directory
# of that name with the two binaries, the udev rule, the background service's unit
# for /usr/local, the menu entry, README.md, LICENSE and install.sh. The release
# workflow builds the tarball this way.
set -eu

[ $# -eq 1 ] || { echo "usage: packaging/tarball/build.sh OUTDIR" >&2; exit 2; }
out=$1
for f in target/release/c40ctl target/release/nuroum-c40; do
    [ -x "$f" ] || { echo "build.sh: $f is missing: run cargo build --release --locked first" >&2; exit 1; }
done

version=$(cargo metadata --no-deps --format-version 1 | jq -r '.packages[0].version')
case $version in
    [0-9]*) ;;
    *) echo "build.sh: can't read the version from Cargo.toml" >&2; exit 1 ;;
esac
name=nuroum-c40-$version-x86_64-linux

stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT
install -d -m 755 "$stage/$name"
install -m 755 target/release/c40ctl target/release/nuroum-c40 packaging/tarball/install.sh "$stage/$name/"
install -m 644 udev/70-nuroum-c40.rules packaging/tarball/nuroum-c40-daemon.service \
    packaging/nuroum-c40.desktop README.md LICENSE "$stage/$name/"

# Owned by root and dated like the last commit, so that unpacking it as root gives
# root's files, and the same commit gives the same tarball.
mtime=${SOURCE_DATE_EPOCH:-$(git log -1 --format=%ct 2>/dev/null || date +%s)}
mkdir -p -- "$out"
tar -C "$stage" --sort=name --owner=0 --group=0 --numeric-owner --mtime="@$mtime" -cf - "$name" \
    | gzip -9n > "$out/$name.tar.gz"
echo "$out/$name.tar.gz"
