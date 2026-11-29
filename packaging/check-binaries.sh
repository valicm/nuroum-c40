#!/bin/sh
# Checks the release binaries against the dependencies that Cargo.toml states for
# the .deb and the .rpm, which are written out by hand (see the comments there).
# It fails if a binary
#   - links a shared library other than glibc's (libc, libm, ld-linux) or libgcc_s,
#     or, for the app, GTK 4, libadwaita, graphene and GLib (glib, gobject, gio);
#   - needs a newer glibc than the floor stated there, or a newer libgcc_s. Weak
#     references don't count: a binary runs without them (that is how Rust's std
#     uses glibc 2.39's pidfd_spawnp).
# It also checks that README.md and the tarball's install.sh give the same glibc
# floor. Run it from the repository's top directory after
# `cargo build --release --locked`; the release workflow runs it before packaging.
set -eu

fail=0
problem() {
    printf 'check-binaries.sh: %s\n' "$*" >&2
    fail=1
}

# The floors, as the .deb and the .rpm state them.
glibc=$(sed -n 's/^ *"libc6 (>= \([0-9.]*\))",$/\1/p' Cargo.toml)
rpm_glibc=$(sed -n 's/^"libc\.so\.6(GLIBC_\([0-9.]*\))(64bit)" = ""$/\1/p' Cargo.toml)
gcc=$(sed -n 's/^"libgcc_s\.so\.1(GCC_\([0-9.]*\))(64bit)" = ""$/\1/p' Cargo.toml)
if [ -z "$glibc" ] || [ "$glibc" != "$rpm_glibc" ] || [ -z "$gcc" ]; then
    echo "check-binaries.sh: Cargo.toml must state one glibc floor for the .deb and the .rpm, and a libgcc_s one" >&2
    exit 1
fi
grep -q "glibc $glibc" README.md || problem "README.md doesn't say glibc $glibc"
grep -qx "glibc_min=$glibc" packaging/tarball/install.sh || problem "install.sh's glibc_min isn't $glibc"

# Is version $1 the same as $2, or older?
not_newer() {
    [ "$(printf '%s\n%s\n' "$1" "$2" | sort -V | tail -n 1)" = "$2" ]
}

# The newest version named $2<version> (GLIBC_ or GCC_) that binary $1 needs,
# leaving out the weak references.
newest() {
    readelf -V --wide "$1" \
        | awk -v p="$2" '$2 == "Name:" && index($3, p) == 1 && $5 != "WEAK" { print substr($3, length(p) + 1) }' \
        | sort -V | tail -n 1
}

for bin in target/release/c40ctl target/release/nuroum-c40; do
    if [ ! -x "$bin" ]; then
        problem "$bin is missing: run cargo build --release --locked first"
        continue
    fi
    libs=$(readelf -d --wide "$bin" | sed -n 's/.*(NEEDED).*\[\(.*\)\]$/\1/p')
    for lib in $libs; do
        case $bin:$lib in
            *:libc.so.6 | *:libm.so.6 | *:ld-linux-x86-64.so.2 | *:libgcc_s.so.1) ;;
            */nuroum-c40:libgtk-4.so.1 | */nuroum-c40:libadwaita-1.so.0 | */nuroum-c40:libgraphene-1.0.so.0) ;;
            */nuroum-c40:libglib-2.0.so.0 | */nuroum-c40:libgobject-2.0.so.0 | */nuroum-c40:libgio-2.0.so.0) ;;
            *) problem "$bin links $lib: add it to the dependencies in Cargo.toml, and here" ;;
        esac
    done
    need_glibc=$(newest "$bin" GLIBC_)
    need_gcc=$(newest "$bin" GCC_)
    # shellcheck disable=SC2086 # one line: the names are separated by spaces
    printf '%s: links %s; needs glibc %s, libgcc_s GCC_%s\n' "$bin" "$(echo $libs)" "$need_glibc" "$need_gcc"
    not_newer "$need_glibc" "$glibc" || problem "$bin needs glibc $need_glibc, newer than the floor $glibc in Cargo.toml"
    not_newer "$need_gcc" "$gcc" || problem "$bin needs libgcc_s GCC_$need_gcc, newer than GCC_$gcc in Cargo.toml"
done
exit $fail
