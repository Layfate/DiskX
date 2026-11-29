#!/usr/bin/env bash
# Builds the DiskX Debian packages for the reference distribution
# (Ubuntu 24.04 LTS, x86-64) from already-built release binaries.
#
#   packaging/deb/build.sh --version 0.9.0 [--bin target/release] [--ui web/dist] [--out dist]
#                          [--src DIR]
#
# --src is the source tree whose units, example configs and docs go in (by
# default this one); CI uses it to package an earlier release for upgrade
# tests.
#
# Produces, in --out:
#   diskx_<version>_amd64.deb        server, CLI, storage helper, units,
#                                      dashboard, docs
#   diskx-agent_<version>_amd64.deb  the optional Linux client agent
#
# The packages are reproducible for a given input: file times come from
# SOURCE_DATE_EPOCH (default: the last commit's time), ownership is root,
# and the member order is fixed.

set -Eeuo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
VERSION=""
BIN=$REPO/target/release
UI=""
OUT=$REPO/dist

usage() { sed -n '2,18p' "$0" >&2; exit 2; }
while [ $# -gt 0 ]; do
    case $1 in
        --version) VERSION=$2; shift 2 ;;
        --bin) BIN=$2; shift 2 ;;
        --ui) UI=$2; shift 2 ;;
        --out) OUT=$2; shift 2 ;;
        --src) REPO=$(cd "$2" && pwd); shift 2 ;;
        *) usage ;;
    esac
done
[ -n "$VERSION" ] || usage
# Debian versions: digits first; letters, digits, . + ~ after.
[[ $VERSION =~ ^[0-9][A-Za-z0-9.+~]*$ ]] || { echo "bad version: $VERSION" >&2; exit 2; }
for b in diskx diskx-server diskx-helper diskx-agent; do
    [ -x "$BIN/$b" ] || { echo "missing $BIN/$b; build with cargo build --release --locked" >&2; exit 1; }
done
command -v dpkg-deb > /dev/null || { echo "dpkg-deb is required" >&2; exit 1; }

export SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-$(git -C "$REPO" log -1 --format=%ct 2>/dev/null || date +%s)}
mkdir -p "$OUT"
OUT=$(cd "$OUT" && pwd)
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

# The newest glibc symbol version the binaries need.
glibc_floor() {
    objdump -T "$@" 2>/dev/null | grep -o 'GLIBC_[0-9][0-9.]*' | sed 's/GLIBC_//' | sort -uV | tail -n 1
}

# Debian ships stripped binaries; strip is deterministic.
strip_all() {
    strip --strip-unneeded --remove-section=.comment --remove-section=.note "$@"
}

doc_files() { # dest
    install -d -m 0755 "$1"
    install -m 0644 "$REPO/README.md" "$REPO/CHANGELOG.md" "$REPO/SECURITY.md" "$REPO/BENCHMARKS.md" "$1/"
    local f
    for f in "$REPO"/docs/*.md "$REPO"/docs/lab/*.md; do
        install -m 0644 "$f" "$1/"
    done
    {
        echo "Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/"
        echo "Upstream-Name: DiskX"
        echo "Source: https://github.com/Layfate/DiskX"
        echo
        echo "Files: *"
        echo "Copyright: 2026 DiskX contributors"
        echo "License: Apache-2.0"
        echo " On Debian systems, the full text is in /usr/share/common-licenses/Apache-2.0."
        if [ -f "$REPO/THIRD-PARTY-NOTICES.md" ]; then
            echo
            echo "Comment: The binaries link Rust crates and the dashboard bundles"
            echo " JavaScript packages under their own licenses; see THIRD-PARTY-NOTICES.md."
        fi
    } > "$1/copyright"
    chmod 0644 "$1/copyright"
    # Native package: the upstream changelog is the package changelog.
    gzip -9n < "$REPO/CHANGELOG.md" > "$1/changelog.gz"
    chmod 0644 "$1/changelog.gz"
    [ ! -f "$REPO/THIRD-PARTY-NOTICES.md" ] || install -m 0644 "$REPO/THIRD-PARTY-NOTICES.md" "$1/"
}

finish() { # root control-template package
    local root=$1 template=$2 package=$3 floor size
    floor=$(glibc_floor "$root"/usr/bin/*)
    size=$(du -sk --apparent-size "$root" | cut -f1)
    install -d -m 0755 "$root/DEBIAN"
    sed -e "s/@VERSION@/$VERSION/" -e "s/@GLIBC@/${floor:-2.39}/" -e "s/@SIZE@/$size/" \
        "$HERE/$template" > "$root/DEBIAN/control"
    (cd "$root" && find . -path ./DEBIAN -prune -o -type f -print0 | LC_ALL=C sort -z \
        | xargs -0 md5sum | sed 's| \./| |') > "$root/DEBIAN/md5sums"
    find "$root" -exec touch --no-dereference --date="@$SOURCE_DATE_EPOCH" {} +
    dpkg-deb --root-owner-group -Zxz --build "$root" "$OUT/${package}_${VERSION}_amd64.deb" > /dev/null
    echo "$OUT/${package}_${VERSION}_amd64.deb"
}

# --- diskx --------------------------------------------------------------
R=$WORK/diskx
install -d -m 0755 "$R/usr/bin" "$R/usr/lib/systemd/system" "$R/usr/lib/sysusers.d" \
    "$R/usr/share/diskx/examples" "$R/usr/share/diskx/default"
install -m 0755 "$BIN/diskx" "$BIN/diskx-server" "$BIN/diskx-helper" "$R/usr/bin/"
strip_all "$R"/usr/bin/*
install -m 0644 "$REPO/boot/systemd/diskx-server.service" "$REPO/boot/systemd/diskx-helper.service" \
    "$REPO/boot/systemd/diskx-dnsmasq.service" "$R/usr/lib/systemd/system/"
install -m 0644 "$HERE/diskx.sysusers" "$R/usr/lib/sysusers.d/diskx.conf"
install -m 0644 "$REPO/config/diskx.example.toml" "$REPO/config/helper.example.toml" \
    "$R/usr/share/diskx/examples/"
# The configuration a fresh install starts from: the example, with the
# packaged dashboard switched on.
sed 's|^# ui_dir = "/usr/share/diskx/ui"|ui_dir = "/usr/share/diskx/ui"|' \
    "$REPO/config/diskx.example.toml" > "$R/usr/share/diskx/default/diskx.toml"
install -m 0644 "$REPO/config/helper.example.toml" "$R/usr/share/diskx/default/helper.toml"
if [ -n "$UI" ]; then
    [ -f "$UI/index.html" ] || { echo "$UI has no index.html; build it with pnpm --dir web build" >&2; exit 1; }
    install -d -m 0755 "$R/usr/share/diskx/ui"
    cp -r "$UI"/. "$R/usr/share/diskx/ui/"
    find "$R/usr/share/diskx/ui" -type d -exec chmod 0755 {} + -o -type f -exec chmod 0644 {} +
else
    # No dashboard in this build: leave ui_dir off.
    sed -i 's|^ui_dir = |# ui_dir = |' "$R/usr/share/diskx/default/diskx.toml"
fi
doc_files "$R/usr/share/doc/diskx"
for s in postinst prerm postrm; do
    install -D -m 0755 "$HERE/diskx.$s" "$R/DEBIAN/$s"
done
finish "$R" control.diskx diskx

# --- diskx-agent ----------------------------------------------------------
A=$WORK/agent
install -d -m 0755 "$A/usr/bin" "$A/usr/lib/systemd/system" "$A/usr/share/diskx/examples"
install -m 0755 "$BIN/diskx-agent" "$A/usr/bin/"
strip_all "$A"/usr/bin/*
install -m 0644 "$REPO/boot/systemd/diskx-agent.service" "$A/usr/lib/systemd/system/"
install -m 0644 "$REPO/config/agent.example.toml" "$A/usr/share/diskx/examples/"
install -d -m 0755 "$A/usr/share/doc/diskx-agent"
install -m 0644 "$R/usr/share/doc/diskx/copyright" "$R/usr/share/doc/diskx/changelog.gz" \
    "$A/usr/share/doc/diskx-agent/"
for s in postinst prerm postrm; do
    install -D -m 0755 "$HERE/diskx-agent.$s" "$A/DEBIAN/$s"
done
finish "$A" control.diskx-agent diskx-agent
