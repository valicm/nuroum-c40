#!/bin/sh
# Installs the Nuroum C40 tools from the release tarball, on distributions that
# can't use the .deb or the .rpm. Run it from the unpacked tarball as your own
# user: it uses sudo only where your user can't write (with the default prefix,
# that is everything: it all goes below /usr/local and /etc).
#
#   ./install.sh                 install to /usr/local
#   ./install.sh --prefix DIR    install below DIR instead
#   ./install.sh --uninstall     remove what an install put there (same --prefix)
#
# What goes where, PREFIX being /usr/local unless --prefix says otherwise:
#
#   PREFIX/bin/c40ctl, PREFIX/bin/nuroum-c40           the CLI and the desktop app
#   PREFIX/share/applications/nuroum-c40.desktop       the app's menu entry
#   PREFIX/lib/systemd/user/nuroum-c40-daemon.service  the background service (off)
#   PREFIX/share/doc/nuroum-c40/                       README.md and LICENSE
#   /etc/udev/rules.d/70-nuroum-c40.rules              lets the logged-in user use
#                                                      the camera's vendor controls
#
# With DESTDIR=/some/dir, all of it goes below /some/dir instead (a staged install,
# for packaging or testing), and the running system is left alone.

set -eu
umask 022

name=nuroum-c40
rule=70-nuroum-c40.rules
unit=nuroum-c40-daemon.service
# The binaries need this glibc or a newer one; Cargo.toml states the same floor
# for the .deb and the .rpm.
glibc_min=2.35

say() { printf '%s\n' "$*"; }
die() { printf 'install.sh: %s\n' "$*" >&2; exit 1; }

usage() {
    cat <<'EOF'
usage: ./install.sh [--prefix DIR] [--uninstall]

  --prefix DIR   install below DIR instead of /usr/local
  --uninstall    remove what an install put there (give the same --prefix)

The udev rule always goes to /etc/udev/rules.d. With DESTDIR set, everything
goes below $DESTDIR instead, and udev is left alone.
EOF
}

prefix=/usr/local
uninstall=false
while [ $# -gt 0 ]; do
    case $1 in
        --prefix) [ $# -ge 2 ] || die "--prefix needs a directory"; prefix=$2; shift 2 ;;
        --prefix=*) prefix=${1#--prefix=}; shift ;;
        --uninstall) uninstall=true; shift ;;
        -h | --help) usage; exit 0 ;;
        *) usage >&2; exit 2 ;;
    esac
done

# The prefix ends up in the unit, in the menu entry and in sed commands: allow an
# absolute path of plain characters only, without . or .. components.
case $prefix in
    /*) ;;
    *) die "--prefix must be an absolute path: $prefix" ;;
esac
case $prefix in
    *[!A-Za-z0-9._/+-]*) die "--prefix may only contain letters, digits and . _ + - /" ;;
    *//* | */./* | */../* | */. | */..) die "--prefix must be a plain path: $prefix" ;;
esac
while [ "$prefix" != / ] && [ "${prefix%/}" != "$prefix" ]; do prefix=${prefix%/}; done
case $prefix in
    / | /usr) die "$prefix belongs to your distribution's packages: use the .deb or the .rpm, or another --prefix" ;;
esac

destdir=${DESTDIR:-}
case $destdir in
    '' | /*) ;;
    *) die "DESTDIR must be an absolute path: $destdir" ;;
esac
while [ "${destdir%/}" != "$destdir" ]; do destdir=${destdir%/}; done

here=$(cd -- "$(dirname -- "$0")" && pwd)
bindir=$prefix/bin
appdir=$prefix/share/applications
unitdir=$prefix/lib/systemd/user
docdir=$prefix/share/doc/$name
ruledir=/etc/udev/rules.d

# Runs the command after the first argument, through sudo if this user can't write
# to the directory named first (or, if it doesn't exist yet, to the nearest parent
# that does, where it would be created).
as_needed() {
    probe=$1
    shift
    while [ ! -e "$probe" ]; do probe=$(dirname -- "$probe"); done
    if [ -w "$probe" ]; then
        "$@"
    elif command -v sudo >/dev/null 2>&1; then
        sudo -- "$@"
    else
        die "can't write to $probe, and sudo isn't available: run install.sh as root"
    fi
}

# Copies the files after the first two arguments into the directory $2 with mode
# $1, creating the directory first if it is missing. Directories that exist keep
# their owner and mode (install -d would reset the mode).
put() {
    put_mode=$1
    put_dir=$2
    shift 2
    [ -d "$put_dir" ] || as_needed "$put_dir" mkdir -p -- "$put_dir"
    as_needed "$put_dir" install -m "$put_mode" "$@" "$put_dir/"
}

# Is the version $1 (major.minor) the same as $2, or newer?
at_least() {
    a_major=${1%%.*}
    a_minor=${1#*.}
    a_minor=${a_minor%%[!0-9]*}
    b_major=${2%%.*}
    b_minor=${2#*.}
    b_minor=${b_minor%%[!0-9]*}
    [ "$a_major" -gt "$b_major" ] || { [ "$a_major" -eq "$b_major" ] && [ "$a_minor" -ge "$b_minor" ]; }
}

check_system() {
    machine=$(uname -m)
    [ "$machine" = x86_64 ] || die "these binaries are for x86_64 computers, and this one is $machine"
    have=$(getconf GNU_LIBC_VERSION 2>/dev/null || :)
    have=${have#glibc }
    case $have in
        [0-9]*.[0-9]*) ;;
        *) die "these binaries need glibc $glibc_min or newer, and this system has no glibc" ;;
    esac
    at_least "$have" "$glibc_min" || die "these binaries need glibc $glibc_min or newer; this system has $have"
}

# Makes udev read its rules again and apply them to the hidraw nodes that exist now.
# Not fatal: udev also notices the change by itself, at the latest when the camera
# is plugged in.
reload_udev() {
    command -v udevadm >/dev/null 2>&1 || return 0
    say "* reloading the udev rules"
    as_needed "$ruledir" udevadm control --reload-rules || say "  (that failed: replug the camera after a restart)"
    as_needed "$ruledir" udevadm trigger --subsystem-match=hidraw --action=change || :
}

do_install() {
    for f in c40ctl nuroum-c40 "$rule" "$unit" "$name.desktop" README.md LICENSE; do
        [ -f "$here/$f" ] || die "$here/$f is missing: run install.sh from the unpacked release tarball"
    done
    [ -n "$destdir" ] || check_system
    upgrade=false
    [ ! -e "$destdir$bindir/c40ctl" ] || upgrade=true

    # The unit and the menu entry name the binaries by path: point them at this prefix.
    tmp=$(mktemp -d)
    trap 'rm -f -- "$tmp/$unit" "$tmp/$name.desktop"; rmdir -- "$tmp"' EXIT
    sed "s|^ExecStart=/usr/local/bin/c40ctl daemon\$|ExecStart=$bindir/c40ctl daemon|" "$here/$unit" > "$tmp/$unit"
    grep -qxF "ExecStart=$bindir/c40ctl daemon" "$tmp/$unit" || die "$here/$unit isn't the release's unit"
    sed "s|^Exec=nuroum-c40\$|Exec=$bindir/nuroum-c40|" "$here/$name.desktop" > "$tmp/$name.desktop"
    grep -qxF "Exec=$bindir/nuroum-c40" "$tmp/$name.desktop" || die "$here/$name.desktop isn't the release's menu entry"

    say "Installing to $destdir$prefix, and the udev rule to $destdir$ruledir"
    say "(with sudo where your user can't write):"
    say "* $destdir$bindir: c40ctl, nuroum-c40"
    put 755 "$destdir$bindir" "$here/c40ctl" "$here/nuroum-c40"
    say "* $destdir$ruledir/$rule: access to the camera's vendor controls"
    put 644 "$destdir$ruledir" "$here/$rule"
    say "* $destdir$unitdir/$unit: the background service"
    put 644 "$destdir$unitdir" "$tmp/$unit"
    say "* $destdir$appdir/$name.desktop: the app's menu entry"
    put 644 "$destdir$appdir" "$tmp/$name.desktop"
    say "* $destdir$docdir: README.md, LICENSE"
    put 644 "$destdir$docdir" "$here/README.md" "$here/LICENSE"
    [ -n "$destdir" ] || reload_udev

    # systemd looks for user units in /usr/local/lib/systemd/user, not below other
    # prefixes; given the unit's path, it links it in.
    enable=$unit
    [ "$prefix" = /usr/local ] || enable=$unitdir/$unit
    say ""
    if $upgrade; then
        say "Done. Reopen the app if it is open. If you use the background service,"
        say "restart it as your own user:"
        say "    systemctl --user daemon-reload && systemctl --user try-restart $unit"
    else
        say "Done. Next, as your own user (not with sudo):"
        say "  - unplug the camera and plug it back in, so that the udev rule gives you"
        say "    access to its controls"
        say "  - to apply your start-up profile at login and whenever the camera"
        say "    connects, enable the background service:"
        say "        systemctl --user enable --now $enable"
    fi
    if [ "$prefix" != /usr/local ]; then
        say "Your desktop lists the app only if $prefix/share is one of its data"
        say "directories (XDG_DATA_DIRS, or ~/.local/share)."
    fi
    # The app needs GTK 4.14 and libadwaita 1.5 or newer; c40ctl and the service
    # need neither. A missing library is the likely problem; a too old one shows
    # only when the app starts.
    if [ -z "$destdir" ] && command -v ldd >/dev/null 2>&1; then
        missing=$(ldd "$destdir$bindir/nuroum-c40" 2>/dev/null | sed -n 's/^[[:space:]]*\([^[:space:]]*\) => not found$/\1/p' | tr '\n' ' ')
        if [ -n "$missing" ]; then
            say ""
            say "The desktop app won't start yet: it needs GTK 4.14 and libadwaita 1.5 or"
            say "newer, and this system lacks $missing(c40ctl and the service don't need them)."
        fi
    fi
}

# Removes the files given that exist, through sudo where needed.
remove() {
    for f in "$@"; do
        if [ -e "$f" ] || [ -L "$f" ]; then
            as_needed "$(dirname -- "$f")" rm -f -- "$f"
            say "* removed $f"
        fi
    done
}

do_uninstall() {
    say "Removing what an install to $destdir$prefix put there"
    say "(with sudo where your user can't write):"
    remove "$destdir$bindir/c40ctl" "$destdir$bindir/nuroum-c40" \
        "$destdir$ruledir/$rule" "$destdir$unitdir/$unit" "$destdir$appdir/$name.desktop" \
        "$destdir$docdir/README.md" "$destdir$docdir/LICENSE"
    if [ -d "$destdir$docdir" ]; then
        as_needed "$(dirname -- "$destdir$docdir")" rmdir -- "$destdir$docdir" 2>/dev/null || :
    fi
    [ -n "$destdir" ] || reload_udev
    say ""
    say "Done. If you enabled the background service, disable it as your own user:"
    say "    systemctl --user disable --now $unit"
}

if $uninstall; then
    do_uninstall
else
    do_install
fi
