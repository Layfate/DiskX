# Install, upgrade, rollback and uninstall (v0.9.0)

DiskX ships as two Debian packages for the reference distribution,
Ubuntu 24.04 LTS on x86-64:

| Package | Holds |
| --- | --- |
| `diskx` | `diskx-server`, the `diskx` CLI, `diskx-helper`, their systemd units, the web dashboard, and these docs |
| `diskx-agent` | The optional Linux client agent and its unit |

Build them from a release build with `packaging/deb/build.sh` (see
[Building packages](#building-packages)). Release builds publish them
with checksums and signatures ([docs/release.md](release.md)).

## Install

```sh
sudo apt install ./diskx_<version>_amd64.deb
```

A fresh install:

- Creates the `diskx` system account (`/usr/lib/sysusers.d/diskx.conf`).
- Writes `/etc/diskx/diskx.toml` from the packaged default. The admin
  API is on loopback, boot is `disabled`, and the dashboard is at
  `http://127.0.0.1:7480/ui/`.
- Writes `/etc/diskx/helper.toml` with the account's real UID and GID.
- Writes a new bootstrap token at `/etc/diskx/admin.token`, mode 0600.
- Creates `/var/lib/diskx` and its `import`, `export`, `backups` and
  `tftp` directories.
- Enables and starts `diskx-server` only.

`diskx-helper` and `diskx-dnsmasq` are installed but left disabled.
Nothing answers DHCP, TFTP or iSCSI until you configure a segment and
storage ([network-boot.md](network-boot.md), [storage.md](storage.md)) and
enable them:

```sh
sudo systemctl enable --now diskx-helper      # after editing helper.toml and creating the pool
diskx boot dnsmasq-config | sudo tee /etc/diskx/dnsmasq.conf
sudo systemctl enable --now diskx-dnsmasq     # after setting [boot] and checking the preview
```

The package never edits a file in `/etc/diskx` that already exists.

## Upgrade

1. Take a backup set first: `diskx backups create` ([operations.md](operations.md#backup-and-restore)).
2. Install the newer package:

   ```sh
   sudo apt install ./diskx_<newer>_amd64.deb
   ```

The package restarts the helper first, then the server, if they were
running. Client sessions stay up: LIO keeps serving established iSCSI
sessions while the helper restarts. The boot listener is down for the few
seconds the server takes to start.

When a release adds catalog migrations, the server does this before it
applies them:

- It writes a consistent copy of the catalog to
  `/var/lib/diskx/catalog.db.pre-migration-<schema>`, where `<schema>`
  is the newest migration the catalog had. The journal says `catalog
  copied before upgrading its schema`.
- If a copy for that schema already exists, and the catalog has changed
  since (you upgraded, rolled back and upgraded again), the earlier copy
  becomes `.1` (then `.2`). Identical copies, such as the ones a restart
  loop would take, are not kept twice.

Check the result:

```sh
sudo -u diskx diskx-server catalog status   # state "current", and the copies
diskx doctor
```

## Rollback

An older DiskX cannot open a catalog that a newer one migrated:

- Releases from v0.9.0 on refuse it by name ("the catalog was upgraded by a
  newer DiskX").
- Earlier ones fail on the unknown migration.

Either way the server does not start, and the catalog is not changed.
Simply installing the older package therefore leaves the server stopped,
and the package says so. Roll the catalog back first, **while the newer
package is still installed**, because only it knows both schemas:

```sh
sudo systemctl stop diskx-server
sudo -u diskx diskx-server catalog rollback --yes
sudo apt install --allow-downgrades ./diskx_<older>_amd64.deb
```

`catalog rollback`:

- Refuses to run while something answers on the admin listener.
- Checks the newest pre-migration copy (or `--to <copy>`) with SQLite's
  integrity check.
- Moves the current catalog, with any write-ahead log, to
  `catalog.db.rolled-back-<UTC time>`.
- Installs the copy. The copy itself is kept.

What a rollback loses: every catalog change made since the upgrade, such
as enrollments, assignments, operators, image versions, jobs and audit
entries. Volumes created since then stay in the pool:

- `diskx storage orphans` lists those the catalog no longer knows.
  DiskX never removes them, so check each one and `lvremove` it by hand.
- A session that the older catalog records, but whose volume changed,
  becomes `unknown`. Settle it with `diskx storage recover`
  ([storage.md](lab/storage.md)).

If you need the changes made since the upgrade, restore a backup set
instead.

If you already installed the older package, reinstall the newer one, then
follow the steps above. Nothing was lost in between.

## Uninstall

1. Detach clients first. Boot every client off DiskX, or wait until
   `diskx storage sessions` shows none logged in. Removing the package
   stops the helper and the boot listener, but leaves LIO exports in the
   kernel.
2. Remove the package:

   ```sh
   sudo apt remove diskx     # stops and removes the programs; keeps /etc/diskx and /var/lib/diskx
   sudo apt purge diskx      # also deletes the generated diskx.toml, helper.toml, admin.token and dnsmasq.conf
   ```

Purge still keeps `/var/lib/diskx`: the catalog, backup sets and imports
are yours to delete. The `diskx` account is kept too, as Debian does for
system accounts. Reinstalling after a `remove` picks up the existing
configuration and catalog unchanged.

Thin volumes in the pool are never touched by the package. After a purge,
remove the pool's `dsk-*` volumes with LVM if you no longer need them.

## Building packages

```sh
cargo build --release --locked
pnpm --dir web install --frozen-lockfile && pnpm --dir web build
packaging/deb/build.sh --version 0.9.0 --ui web/dist --out dist
```

The build is reproducible. File times come from `SOURCE_DATE_EPOCH`
(default: the last commit's time), and CI builds the packages twice and
compares their bytes. The `libc6` dependency is the newest glibc symbol
version the binaries use.

## Evidence

- `apps/server/tests/upgrade.rs` covers the catalog guard:
  - an older catalog is copied, then migrated, with its data intact,
  - the copy is the old schema, and rolling back to it works,
  - a catalog from a newer DiskX is refused,
  - an up-to-date catalog gets no copy,
  - a repeated attempt keeps one copy,
  - re-upgrading after a rollback keeps a fresh copy and the earlier one,
  - `catalog status` reports without migrating, and `catalog rollback`
    refuses an unusable copy without changing anything, and
  - released migrations never change (`migrations/CHECKSUMS`).
- The CI `package` job (`tests/package/lifecycle.sh`) uses the real
  packages under the runner's systemd. The previous release's stand-in is
  the last v0.7.0 commit (catalog schema 4), packaged with its own units
  and configs. The job runs:
  - a fresh install, with permissions, loopback-only listeners, boot
    disabled and no DHCP/TFTP ports open,
  - an upgrade, with the catalog copied, the data kept and the
    configuration unchanged,
  - a downgrade without rollback, where the older server does not start,
    the catalog is unchanged, and re-upgrading recovers,
  - the rollback, where the older server runs on the rolled-back catalog,
    without the changes made after the upgrade,
  - a second upgrade, with a fresh copy,
  - remove, reinstall and purge, and
  - the agent package.
