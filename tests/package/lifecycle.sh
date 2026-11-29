#!/usr/bin/env bash
# Diskora package lifecycle: install, upgrade, a refused downgrade, rollback,
# upgrade again, remove, reinstall and purge, with the real .deb packages
# under the host's systemd. Disposable machines only: it installs and
# purges the diskora package and deletes /var/lib/diskora at the end.
#
#   sudo EVIDENCE_DIR=evidence/package tests/package/lifecycle.sh OLD.deb NEW.deb [AGENT.deb]
#
# OLD.deb is the previous release (its catalog schema is older), NEW.deb the
# candidate. Results go to $EVIDENCE_DIR/results.jsonl.

set -Eeuo pipefail

[ $# -ge 2 ] || { sed -n '2,10p' "$0" >&2; exit 2; }
OLD=$(realpath "$1")
NEW=$(realpath "$2")
AGENT=${3:+$(realpath "$3")}
REPO=$(cd "$(dirname "$0")/../.." && pwd)
EVIDENCE=${EVIDENCE_DIR:-$REPO/tests/package/evidence/$(date -u +%Y%m%dT%H%M%SZ)}
CATALOG=/var/lib/diskora/catalog.db
FAILED=0

mkdir -p "$EVIDENCE"
: > "$EVIDENCE/results.jsonl"

log() { printf '[%s] %s\n' "$(date -u +%H:%M:%S)" "$*" | tee -a "$EVIDENCE/harness.log" >&2; }
result() { # scenario step status [detail-json]
    printf '{"scenario":"%s","step":"%s","status":"%s","detail":%s}\n' "$1" "$2" "$3" "${4:-null}" \
        >> "$EVIDENCE/results.jsonl"
    log "$1 / $2: $3"
}
die() {
    log "FAILED: $*"
    FAILED=1
    exit 1
}
on_exit() {
    journalctl -u diskora-server --no-pager -o short-iso > "$EVIDENCE/journal-server.txt" 2>&1 || true
    if [ "$FAILED" -eq 0 ]; then log "LIFECYCLE PASSED"; else log "LIFECYCLE FAILED"; fi
}
trap on_exit EXIT
trap 'log "error: line $LINENO: $BASH_COMMAND"; FAILED=1' ERR

pkg_version() { dpkg-deb -f "$1" Version; }
installed_version() { dpkg-query -W -f '${Version}' diskora 2>/dev/null || true; }
apt_install() { # deb label
    DEBIAN_FRONTEND=noninteractive apt-get install -y --allow-downgrades "$1" \
        > "$EVIDENCE/apt-$2.txt" 2>&1 || die "apt-get install $1 failed: $(tail -n 5 "$EVIDENCE/apt-$2.txt")"
}
wait_ready() { # seconds
    local i
    for ((i = 0; i < $1; i++)); do
        diskora status > /dev/null 2>&1 && return 0
        sleep 1
    done
    return 1
}
operators() { diskora --json operators list | python3 -c 'import json,sys; print(" ".join(sorted(o["name"] for o in json.load(sys.stdin)["operators"])))'; }
has_operator() { [[ " $(operators) " == *" $1 "* ]]; }
make_operator() { # name
    rm -f "/root/$1.token"
    diskora operators create "$1" --role viewer --token-out "/root/$1.token" > /dev/null \
        || die "cannot create operator $1"
}
# As the service user; the root shell writes the redirected output.
as_service() { setpriv --reuid diskora --regid diskora --init-groups "$@"; }
catalog_status() { as_service diskora-server --config /etc/diskora/diskora.toml catalog status; }
jfield() { python3 -c "import json,sys; d=json.load(sys.stdin); print($1)"; }
config_sums() { sha256sum /etc/diskora/diskora.toml /etc/diskora/helper.toml /etc/diskora/admin.token; }

preflight() {
    [ "$(id -u)" -eq 0 ] || die "run as root"
    [ -d /run/systemd/system ] || die "systemd is not running"
    [ -z "$(installed_version)" ] || die "diskora is already installed; use a disposable machine"
    [ ! -e /var/lib/diskora ] || die "/var/lib/diskora exists; use a disposable machine"
    {
        echo "date: $(date -u +%FT%TZ)"
        echo "kernel: $(uname -r)"
        grep PRETTY_NAME /etc/os-release
        echo "systemd: $(systemctl --version | head -n 1)"
        echo "dpkg: $(dpkg --version | head -n 1)"
        for d in "$OLD" "$NEW" ${AGENT:+"$AGENT"}; do
            echo "$(basename "$d"): $(pkg_version "$d") sha256 $(sha256sum "$d" | cut -d' ' -f1)"
        done
    } > "$EVIDENCE/environment.txt"
    dpkg-deb -I "$NEW" > "$EVIDENCE/new-control.txt"
    dpkg-deb -c "$NEW" > "$EVIDENCE/new-contents.txt"
}

scenario_install() {
    log "=== install $(pkg_version "$OLD")"
    apt_install "$OLD" install-old
    wait_ready 30 || die "the server did not become ready after a fresh install"
    systemctl is-enabled diskora-server.service > /dev/null || die "diskora-server is not enabled"
    systemctl is-active diskora-server.service > /dev/null || die "diskora-server is not running"
    # Boot services stay off until configured.
    ! systemctl is-enabled diskora-helper.service > /dev/null 2>&1 || die "the helper was enabled"
    ! systemctl is-active diskora-dnsmasq.service > /dev/null 2>&1 || die "dnsmasq is running"
    id diskora > "$EVIDENCE/account.txt"
    stat -c '%a %U:%G %n' /etc/diskora /etc/diskora/* /var/lib/diskora /var/lib/diskora/* \
        > "$EVIDENCE/permissions-install.txt"
    [ "$(stat -c '%a %U' /etc/diskora/admin.token)" = "600 diskora" ] || die "token permissions"
    [ "$(stat -c '%a' /etc/diskora)" = 750 ] || die "/etc/diskora permissions"
    grep -q '^mode = "disabled"' /etc/diskora/diskora.toml || die "boot is not disabled by default"
    ! ss -lun | grep -qE ':(67|69|4011)\b' || die "something listens on DHCP/TFTP ports"
    ss -ltn | grep -q '127.0.0.1:7480' || die "the admin listener is not on loopback"
    local uid
    uid=$(id -u diskora)
    grep -q "^allowed_uids = \[$uid\]" /etc/diskora/helper.toml || die "helper.toml does not allow uid $uid"
    make_operator before-upgrade
    config_sums > "$EVIDENCE/config-sums-install.txt"
    result install fresh passed "{\"version\":\"$(installed_version)\"}"
}

scenario_upgrade() {
    log "=== upgrade to $(pkg_version "$NEW")"
    local before
    before=$(sha256sum "$CATALOG" | cut -d' ' -f1)
    apt_install "$NEW" upgrade
    wait_ready 30 || die "the server did not become ready after the upgrade"
    [ "$(installed_version)" = "$(pkg_version "$NEW")" ] || die "wrong version after upgrade"
    has_operator before-upgrade || die "the operator created before the upgrade is gone"
    config_sums | diff "$EVIDENCE/config-sums-install.txt" - > /dev/null \
        || die "the upgrade changed files under /etc/diskora"
    catalog_status > "$EVIDENCE/catalog-status-upgrade.json"
    [ "$(jfield "d['state']" < "$EVIDENCE/catalog-status-upgrade.json")" = current ] \
        || die "the catalog is not current after the upgrade"
    local copy schema
    copy=$(jfield "d['copies'][-1]['path']" < "$EVIDENCE/catalog-status-upgrade.json")
    schema=$(jfield "d['copies'][-1]['schema']" < "$EVIDENCE/catalog-status-upgrade.json")
    [ -f "$copy" ] || die "no pre-migration copy"
    journalctl -u diskora-server --no-pager | grep -q "catalog copied before upgrading its schema" \
        || die "the server did not log the pre-migration copy"
    make_operator after-upgrade
    result upgrade in-place passed \
        "{\"from\":\"$(pkg_version "$OLD")\",\"to\":\"$(installed_version)\",\"copy_schema\":$schema,\"catalog_sha256_before\":\"$before\"}"
}

scenario_refused_downgrade() {
    log "=== downgrade without rolling the catalog back"
    systemctl stop diskora-server.service
    local before
    before=$(sha256sum "$CATALOG" | cut -d' ' -f1)
    apt_install "$OLD" downgrade-refused
    grep -q "roll the catalog back first" "$EVIDENCE/apt-downgrade-refused.txt" \
        || die "the package did not warn that the server failed to start"
    sleep 3
    ! wait_ready 5 || die "the older server opened a newer catalog"
    journalctl -u diskora-server --no-pager -n 50 > "$EVIDENCE/journal-downgrade-refused.txt"
    systemctl stop diskora-server.service || true
    [ "$(sha256sum "$CATALOG" | cut -d' ' -f1)" = "$before" ] \
        || die "the older server changed the newer catalog"
    result downgrade refused-and-unchanged passed
    # Back to the candidate: nothing was lost.
    apt_install "$NEW" reupgrade
    wait_ready 30 || die "the server did not start after re-upgrading"
    has_operator before-upgrade || die "operator before-upgrade lost after the refused downgrade"
    has_operator after-upgrade || die "operator after-upgrade lost after the refused downgrade"
    result downgrade recovered-by-reupgrade passed
}

scenario_rollback() {
    log "=== rollback: catalog first, then the older package"
    systemctl stop diskora-server.service
    as_service diskora-server --config /etc/diskora/diskora.toml catalog rollback \
        > "$EVIDENCE/rollback-no-yes.txt" 2>&1 && die "rollback ran without --yes"
    as_service diskora-server --config /etc/diskora/diskora.toml catalog rollback --yes \
        > "$EVIDENCE/rollback.json" 2> "$EVIDENCE/rollback.log" \
        || die "catalog rollback failed: $(tail -n 5 "$EVIDENCE/rollback.log")"
    local aside
    aside=$(jfield "d['set_aside']" < "$EVIDENCE/rollback.json")
    [ -f "$aside" ] || die "the upgraded catalog was not kept at $aside"
    apt_install "$OLD" rollback
    wait_ready 30 || die "the older server did not start on the rolled-back catalog"
    [ "$(installed_version)" = "$(pkg_version "$OLD")" ] || die "wrong version after rollback"
    has_operator before-upgrade || die "the rolled-back catalog lost data from before the upgrade"
    ! has_operator after-upgrade || die "the rolled-back catalog holds changes made after the upgrade"
    make_operator after-rollback
    result rollback catalog-and-package passed "{\"set_aside\":\"$aside\"}"
}

scenario_upgrade_again() {
    log "=== upgrade again after the rollback"
    apt_install "$NEW" upgrade-again
    wait_ready 30 || die "the server did not start after upgrading again"
    has_operator after-rollback || die "changes made after the rollback were lost"
    catalog_status > "$EVIDENCE/catalog-status-upgrade-again.json"
    local generations
    generations=$(jfield "len(d['copies'])" < "$EVIDENCE/catalog-status-upgrade-again.json")
    [ "$generations" -ge 2 ] || die "the second upgrade did not keep a fresh pre-migration copy"
    result upgrade again-after-rollback passed "{\"copies\":$generations}"
}

scenario_remove_reinstall_purge() {
    log "=== remove, reinstall, purge"
    DEBIAN_FRONTEND=noninteractive apt-get remove -y diskora > "$EVIDENCE/apt-remove.txt" 2>&1 \
        || die "remove failed"
    ! systemctl is-active diskora-server.service > /dev/null 2>&1 || die "the server still runs after remove"
    [ ! -e /usr/bin/diskora-server ] || die "binaries left after remove"
    [ ! -e /usr/lib/systemd/system/diskora-server.service ] || die "unit left after remove"
    [ -f /etc/diskora/diskora.toml ] || die "remove deleted the configuration"
    [ -f "$CATALOG" ] || die "remove deleted the catalog"
    result uninstall remove-keeps-config-and-data passed

    apt_install "$NEW" reinstall
    wait_ready 30 || die "the server did not start after reinstalling"
    has_operator after-rollback || die "reinstall lost the catalog"
    result uninstall reinstall-reuses-data passed

    DEBIAN_FRONTEND=noninteractive apt-get purge -y diskora > "$EVIDENCE/apt-purge.txt" 2>&1 \
        || die "purge failed"
    [ ! -e /etc/diskora/diskora.toml ] || die "purge left diskora.toml"
    [ ! -e /etc/diskora/admin.token ] || die "purge left admin.token"
    [ -f "$CATALOG" ] || die "purge deleted the catalog"
    grep -q "/var/lib/diskora .* was kept" "$EVIDENCE/apt-purge.txt" || die "purge did not say the data was kept"
    [ -z "$(systemctl list-unit-files 'diskora-*' --no-legend 2>/dev/null)" ] || die "unit files left after purge"
    [ -z "$(find /etc/systemd/system -name 'diskora-*' 2>/dev/null)" ] || die "enablement links left after purge"
    [ -z "$(installed_version)" ] || die "the package is still known to dpkg"
    ls -la /var/lib/diskora > "$EVIDENCE/after-purge.txt"
    result uninstall purge passed
    rm -rf /var/lib/diskora
}

scenario_agent() {
    [ -n "$AGENT" ] || return 0
    log "=== agent package"
    apt_install "$AGENT" agent
    systemctl is-enabled diskora-agent.service > /dev/null || die "the agent is not enabled"
    ! systemctl is-active diskora-agent.service > /dev/null 2>&1 || die "the agent runs without a config"
    systemctl show -p ConditionResult diskora-agent.service > "$EVIDENCE/agent-condition.txt"
    DEBIAN_FRONTEND=noninteractive apt-get purge -y diskora-agent > "$EVIDENCE/apt-agent-purge.txt" 2>&1 \
        || die "agent purge failed"
    [ ! -e /usr/bin/diskora-agent ] || die "agent binary left"
    result agent install-and-purge passed
}

preflight
scenario_install
scenario_upgrade
scenario_refused_downgrade
scenario_rollback
scenario_upgrade_again
scenario_remove_reinstall_purge
scenario_agent
