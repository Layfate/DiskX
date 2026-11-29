#!/usr/bin/env bash
# Assembles a Diskora release into OUT from an already-built tree:
#
#   cargo build --release --locked && pnpm --dir web build
#   packaging/release.sh --version 1.0.0 [--out dist] [--sbom]
#
# OUT receives:
#   diskora_<deb version>_amd64.deb, diskora-agent_<deb version>_amd64.deb
#   diskora-<version>-x86_64-linux.tar.gz   binaries, units, configs, UI, docs
#   diskora-<version>-source.tar.gz         git archive of HEAD
#   diskora-<version>-THIRD-PARTY-NOTICES.md
#   diskora-<version>-*.cdx.json            with --sbom (cargo-cyclonedx, npx)
#   SHA256SUMS
#
# Signing is the release workflow's job (.github/workflows/release.yml).
# Everything here is reproducible from the same commit and inputs.

set -Eeuo pipefail

REPO=$(cd "$(dirname "$0")/.." && pwd)
VERSION=""
OUT=$REPO/dist
SBOM=0
usage() { sed -n '2,16p' "$0" >&2; exit 2; }
while [ $# -gt 0 ]; do
    case $1 in
        --version) VERSION=$2; shift 2 ;;
        --out) OUT=$2; shift 2 ;;
        --sbom) SBOM=1; shift ;;
        *) usage ;;
    esac
done
[ -n "$VERSION" ] || usage
[[ $VERSION =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.]+)?$ ]] || { echo "not a semantic version: $VERSION" >&2; exit 2; }
[ -f "$REPO/web/dist/index.html" ] || { echo "build the dashboard first: pnpm --dir web build" >&2; exit 1; }

cd "$REPO"
export SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-$(git log -1 --format=%ct)}
mkdir -p "$OUT"
OUT=$(cd "$OUT" && pwd)
# Debian sorts a pre-release before its release with "~".
DEB_VERSION=${VERSION/-/\~}

python3 packaging/notices.py --out THIRD-PARTY-NOTICES.md
packaging/deb/build.sh --version "$DEB_VERSION" --ui web/dist --out "$OUT" > /dev/null

name="diskora-$VERSION-x86_64-linux"
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
root=$stage/$name
install -d "$root/bin" "$root/systemd" "$root/config" "$root/ui" "$root/docs" "$root/migrations"
install -m 0755 target/release/diskora target/release/diskora-server \
    target/release/diskora-helper target/release/diskora-agent "$root/bin/"
install -m 0644 boot/systemd/*.service "$root/systemd/"
install -m 0644 config/*.toml "$root/config/"
cp -r web/dist/. "$root/ui/"
cp -r docs/. "$root/docs/"
install -m 0644 migrations/* "$root/migrations/"
install -m 0644 LICENSE README.md CHANGELOG.md SECURITY.md THIRD-PARTY-NOTICES.md "$root/"
find "$root" -type d -exec chmod 0755 {} +
tar --sort=name --owner=0 --group=0 --numeric-owner --mtime="@$SOURCE_DATE_EPOCH" \
    -C "$stage" -cf - "$name" | gzip -n > "$OUT/$name.tar.gz"
git archive --format=tar --prefix="diskora-$VERSION/" HEAD | gzip -n > "$OUT/diskora-$VERSION-source.tar.gz"
install -m 0644 THIRD-PARTY-NOTICES.md "$OUT/diskora-$VERSION-THIRD-PARTY-NOTICES.md"

if [ "$SBOM" = 1 ]; then
    cargo cyclonedx --all-features --format json --spec-version 1.5
    while IFS= read -r -d '' f; do
        cp "$f" "$OUT/diskora-$VERSION-$(basename "$f")"
    done < <(find apps crates -name '*.cdx.json' -print0)
    npx --yes @cyclonedx/cdxgen@12 -t js --required-only --no-recurse \
        -o "$OUT/diskora-$VERSION-web.cdx.json" web
fi

rm -f "$OUT/SHA256SUMS"
sums=$(cd "$OUT" && find . -maxdepth 1 -type f ! -name '*.sigstore.json' -printf '%f\0' \
    | LC_ALL=C sort -z | xargs -0 sha256sum)
printf '%s\n' "$sums" > "$OUT/SHA256SUMS"
cat "$OUT/SHA256SUMS"
