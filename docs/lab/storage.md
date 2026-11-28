# System-disk storage lab guide (toward v0.2.0 to v0.4.0)

Game libraries as extra LUNs (GameDisk, GameSync) build on this setup. See
[gamedisk.md](gamedisk.md).

This guide sets up Diskora's system-disk storage on a lab server: the
restricted storage helper, an LVM thin pool on a disk set aside for it, and
the LIO iSCSI portal clients boot from. It covers the operator workflow
(images, assignments, resets, snapshots, maintenance), recovery, and removal.

> **Status.** The control plane, the helper protocol and every rule below are
> tested against an in-memory backend that enforces the helper's rules on
> real bytes (`apps/server/tests/storage.rs`). They are also tested in VMs,
> on every push, by `tests/storage/rehearse.sh`: `diskora-server` and
> `diskora-helper` on a real LVM thin pool (loop devices) and LIO, with QEMU
> Legacy and UEFI clients booting through the server's own sanboot scripts.
> That covers RAW import, boots, verified detach, the writeback modes, guest
> writes through a real initiator, snapshots, the read cache, BootStorm, pool
> thresholds, data exhaustion, and SIGKILL mid-import. The VM clients boot
> scratch disks, not an operating system. **No physical system-disk boot, and
> no Windows boot, is claimed.** Use disposable disks only.

## How it fits together

```
operator ─diskora CLI─▶ admin API (loopback, bearer token)
                          │  durable jobs: import, publish, reset, snapshot…
                          ▼
                   diskora-server (user diskora) ── SQLite catalog: intent,
                          │                           backend UUIDs, audit
                          │ /run/diskora/helper.sock (0660, peer UID checked)
                          ▼
                   diskora-helper (root) ── typed requests only
                    ├─ LVM: dsk-* thin volumes in one approved thin pool
                    └─ LIO: dsk-* targets on one approved portal, explicit
                            ACL per initiator, one-way CHAP

client firmware ─PXE─▶ iPXE ─HTTP─▶ /boot/v1/clients/<mac>.ipxe
                                     enrolled + system-disk ⇒ sanboot script
client iPXE ─iSCSI (portal :3260)─▶ its private volume ─thin snapshot of─▶ image version (read-only)
```

Volumes and what they hold:

| Name | Object | Writable | Lifetime |
| --- | --- | --- | --- |
| `dsk-v-<version>` | An image version's base | Never, once validated | Until the version is retired |
| `dsk-c-<session>` | A client's private volume: a thin snapshot of the base | Yes, by that client only | Until reset, or the next boot for `disposable` |
| `dsk-p-<snapshot>` | A crash-consistent snapshot of a private volume | Never | Until deleted or pruned by retention |

Each LIO target is named after its session (`<iqn_prefix>:dsk-c-<session>`),
exports exactly one private volume as LUN 0, and lists exactly one initiator
in its ACL: `<initiator_prefix>:client-<mac without colons>`, with a CHAP
secret generated for that session.

## Trust boundary

Everything in [network-boot.md](network-boot.md#trust-boundary) still holds.
For system-disk boot, add:

- **The CHAP secret travels in the boot script.** iPXE fetches
  `/boot/v1/clients/<mac>.ipxe` over plain HTTP, and the script sets
  `username`/`password` for the sanboot. Anyone who can read boot-segment
  traffic, or request that URL with a client's MAC, learns that session's
  secret. CHAP plus the per-initiator ACL decides *which initiator may log in
  to which target*; it does not protect the segment. Keep the boot and storage
  segments isolated and limited to Diskora clients. A per-session secret is
  replaced whenever the session is replaced (every boot for `disposable`, on
  reset otherwise).
- **CHAP secrets stay out of the API, events, logs and audit.** Session
  responses carry `chap_user` only. The helper logs `chap_user`, never the
  secret. Tests check every listing for the secret.
- **The helper trusts nobody's names.** Every name crossing the socket is
  parsed into a validated type first (`dsk-` followed by `a-z`, `0-9`, `-`;
  IQNs per RFC 3720; CHAP secrets 12–16 alphanumerics). Mutating requests
  carry the LVM UUID the catalog recorded; a volume whose UUID differs is
  refused as `ownership_mismatch`. Read-only bases are never exported.
- **Separate allowlists.** `helper.toml` names the one volume group, thin
  pool, portal, import directories and export directories. The control plane
  cannot widen them, even if compromised. Only UIDs in `allowed_uids` (and
  root) may connect.
- **Bases never change.** A base is protected (`lvchange --permission r`)
  before its version is validated, and every client writes to its own thin
  snapshot.

## Install (Ubuntu 24.04 lab server)

Follow [network-boot.md](network-boot.md#install-ubuntu-2404-lab-server) first,
then:

```sh
sudo apt-get install --no-install-recommends lvm2 targetcli-fb qemu-utils \
     dosfstools ntfs-3g wimtools mtools
sudo install -m 0755 target/release/diskora-helper /usr/bin/
sudo install -d -m 0750 -o diskora -g diskora /var/lib/diskora/import /var/lib/diskora/export
sudo install -m 0644 config/helper.example.toml /etc/diskora/helper.toml   # then edit
sudo install -m 0644 boot/systemd/diskora-helper.service /etc/systemd/system/
```

`targetcli-fb` is not used by Diskora; it is the easiest way to inspect LIO
by hand. Diskora writes configfs directly and never saves LIO configuration
(`/etc/rtslib-fb-target/saveconfig.json`), so a reboot clears every export:
the catalog is the record, and each export is re-created at its client's next
boot.

**Thin pool.** On a disk you are prepared to lose:

```sh
sudo vgcreate diskora /dev/sdX
sudo lvcreate --type thin-pool -l 90%FREE -n pool diskora
sudo lvs -o lv_name,data_percent,metadata_percent diskora
```

Leave free extents in the volume group so the pool's metadata can be extended
if it runs short (`lvextend --poolmetadatasize +1G diskora/pool`).

**Configure.** In `/etc/diskora/helper.toml` set `allowed_uids` and
`socket_gid` to the `diskora` user's UID and GID, `portal` to this server's
address on the storage segment, and the pool names. In
`/etc/diskora/diskora.toml` uncomment `[storage]` with the same `portal`.
Then:

```sh
sudo diskora-helper --config /etc/diskora/helper.toml --check
diskora config check --config /etc/diskora/diskora.toml
sudo systemctl daemon-reload
sudo systemctl enable --now diskora-helper diskora-server
diskora status          # storage: ok
diskora storage status  # pool usage and admission thresholds
```

## Operator workflow

### Images and versions

An image is a named series of versions. A version moves
`draft → validated → published → retired`:

```sh
diskora images create win11
# The source must be inside an import_dirs directory on the server.
diskora images import win11 /var/lib/diskora/import/win11-26100.vhdx \
        --format vhdx --os-build 26100.2605 --driver-profile optiplex-7010
diskora images show win11
diskora images publish win11 1
```

- **Import** records a draft and its volume name, creates the volume, writes
  the source (RAW byte for byte; VHD/VHDX through `qemu-img`), flushes, drops
  the device cache, reads the volume back, protects it, reads it back again,
  and only then marks the version `validated` with its BLAKE3 digest, size and
  partition layout. A failed or cancelled import removes the draft's volume
  (when its UUID proves it is Diskora's) and retires the draft. **It never
  touches the published pointer.**
- **Publish** re-reads the base, refuses on a digest mismatch, then marks the
  version published and moves the image's pointer in one transaction.
- **Sessions stay pinned.** A live session keeps the version it was created
  from. Publishing affects only sessions created afterwards: the next boot of
  a `disposable` client, or the first boot after a reset otherwise.
- **Retire** refuses while anything references the version: the published
  pointer, a live session, a snapshot, or a client pinned to it.
- **Export** copies a version to a new RAW file in an `export_dirs`
  directory and checks the copy's digest.

Imports reserve space: an import is refused when the pool is already past a
threshold, or when writing the source would take data usage past
`max_data_percent`.

### WIM deployment

`--format wim` partitions a new volume (GPT: 260 MiB ESP, 16 MiB MSR, the
rest NTFS), applies one image of the WIM with `wimapply`, and copies the
image's UEFI boot manager files to the ESP. It does **not** create the BCD
store; there is no supported Linux tool for that. The version is recorded
with `boot_files = bcd-required`. To finish it:

1. Assign a client `maintenance` writeback on that version (below) and boot
   it into WinPE with the volume attached (for example `sanhook` from a WinPE
   iPXE entry, or the iBFT a failed `sanboot` leaves).
2. In WinPE: `bcdboot W:\Windows /s S: /f UEFI` (W: the Windows partition,
   S: the ESP).
3. Shut down and promote the session to a new version.

This procedure is written from Microsoft's documentation and has not been run
yet. Operators supply licensed Windows media.

### Assigning a client

```sh
diskora clients enroll <client-id>
diskora clients assign <client-id> system-disk --image win11 --writeback persistent
diskora clients assign <client-id> system-disk --image win11 --version 3 --writeback disposable
```

Writeback modes:

| Mode | At boot | Writes |
| --- | --- | --- |
| `disposable` | A new private volume per boot | Discarded at the next boot, after a verified detach |
| `persistent` | The existing private volume | Kept until `diskora clients reset` |
| `maintenance` | An exclusive writable clone (one per version) | Become a new version with `diskora clients promote` |

Changing a client's assignment never moves its live session. A `disposable`
session is replaced at the next boot. A `persistent` or `maintenance` session
is kept, with a warning in the log, until it is reset.

### What the client gets

```
#!ipxe
echo Diskora: booting win11 v1 (persistent) for 52:54:00:aa:00:01
set initiator-iqn iqn.2026-11.invalid.diskora:client-525400aa0001
set username client-525400aa0001
set password <session secret>
sanboot --keep iscsi:192.168.80.1::::iqn.2026-11.invalid.diskora:dsk-c-<session> || goto failed
```

If the previous session is still logged in (the last OS instance's iSCSI
session has not timed out yet), the client is told to wait 10 seconds and ask
again. When storage cannot serve it (helper down, pool past a threshold, a
session needing recovery) it gets `503` and an exit script, and nothing is
created.

### Reset, snapshots and restore

```sh
diskora clients session <client-id>           # session, and who is logged in now
diskora clients reset <client-id>             # verified detach, then remove the private volume
diskora clients snapshot <client-id> --label "before driver update" --keep
diskora clients snapshots <client-id>
diskora clients restore <client-id> <snapshot-id>
diskora clients delete-snapshot <client-id> <snapshot-id>
```

**Verified detach.** A reset (and a restore, a promotion, and the replacement
of a disposable session) first asks the helper to remove the export. The
helper blocks new logins, checks that no initiator is logged in, and only
then removes the target. If a session is still logged in it restores the
export and answers `busy`; Diskora leaves the session exactly as it was and
the job fails with `session_attached`. Shut the client down and retry.

Snapshots are **crash-consistent**: they capture the volume as it was at one
instant, like a power cut, not a quiesced filesystem. Retention keeps the
newest `snapshot_retention` snapshots per client, not counting ones taken
with `--keep`. Restore needs the client detached, replaces its session with a
new one made from the snapshot, and keeps the snapshot.

### Maintenance and promotion

```sh
diskora clients assign <client-id> system-disk --image win11 --writeback maintenance
# boot it, install updates, shut it down
diskora clients promote <client-id> --note "2026-11 cumulative update"
diskora images publish win11 2
```

Promotion detaches the session (refused while the client is logged in),
snapshots its volume into a new version's base, protects it, records its
digest with the parent version, and removes the maintenance session. The new
version is `validated`, not published.

### Jobs, events and audit

Everything that changes storage is a durable job. `diskora` waits for it by
default and prints the outcome; `--no-wait` returns the job at once.

```sh
diskora jobs list
diskora jobs wait <job-id>
diskora jobs cancel <job-id>
diskora audit --correlation-id <id>
```

- Jobs on the same image or client run one at a time; others run in parallel
  up to `job_workers`.
- `--idempotency-key K` makes a retried request return the original job. The
  same key with a different request is refused (`409 idempotency_conflict`).
- Cancelling a running import stops the copy, removes the draft's volume and
  retires the draft before the job is recorded as cancelled.
- `GET /api/v1/events` is a server-sent event stream of job, version, image,
  session and snapshot state changes.
- The audit log records actor, action, resource, outcome, timestamp and
  correlation ID. Send `X-Correlation-Id` with a request to follow it through
  its job.

## BootStorm: many clients at once

When a room of clients powers on together, every one reads its boot path in
the same minute. BootStorm admits them in bounded waves:

```toml
[storage.bootstorm]
max_booting = 16          # clients in their boot window at once; 0 = no limit
boot_window_seconds = 120 # how long after its script a client counts as booting
max_provisioning = 4      # boots preparing storage (volume, export) at once
retry_seconds = 10        # deferred clients ask again after this, plus jitter
```

- A client whose script is served starts a boot window. Once `max_booting`
  windows are open, other clients get a script that waits
  `retry_seconds` plus a fixed per-MAC jitter (up to half of it), then asks
  again.
- Waiting clients are served first come, first served. A client keeps its
  place across retries, and a later arrival never takes a free slot ahead of
  it. A client that stops asking for three retry periods (it was powered off)
  loses its place.
- A request inside an open window (iPXE asking again during the same boot)
  does not take a second slot. A boot that ends without a sanboot (refused,
  storage unavailable, previous session still attached) frees its slot at
  once.
- `diskora storage metrics` shows clients booting and waiting, admitted and
  deferred totals, and percentiles of the wait and of boot preparation time.

The window is a time budget, not a measurement of the client's progress.
Size it to the slowest client's time from firmware to the point where the OS
stops reading its boot path heavily. The defaults are starting points; tune
them with the storm procedure in [BENCHMARKS.md](../../BENCHMARKS.md).

## Read cache (SmartCache)

An NVMe device can sit in front of the thin pool's data as an LVM dm-cache:

```sh
sudo vgextend diskora /dev/nvme0n1
sudo lvcreate -L 100G -n nvme diskora /dev/nvme0n1
# helper.toml: cache_volume = "nvme"; restart diskora-helper
diskora storage cache attach
diskora storage cache status    # mode, blocks used, dirty blocks, read hit ratio
diskora storage cache detach    # the LV is kept; attach again to reuse it (it is wiped)
```

- **Writethrough only.** A write is acknowledged once it is on the pool. The
  cache never holds the only copy of anything, so losing the NVMe device
  loses no data, and detaching is safe at any time. The helper refuses to
  adopt a cache in any other mode. `dirty_blocks` should always read 0.
- **Coherent by construction.** dm-cache sits in the block path of the
  pool's data, so there is nothing to invalidate. Bases are read-only, and a
  client's writes go to newly allocated thin blocks, so cached base blocks
  stay valid for every session pinned to that version.
- **One cache for everything in the pool**: every image version, private
  volume and snapshot shares it. dm-cache promotes blocks that are read
  repeatedly, which is what many clients booting the same version do.
- The cache LV is created by the operator and named in `helper.toml`. The
  helper never creates PVs or LVs for it, and the control plane cannot name
  another device.
- Attach and detach are online LVM conversions. I/O pauses briefly while the
  device-mapper table is swapped. Do them outside a boot storm.

Whether the cache improves boot times on real hardware is a v0.4.0
measurement that has not been made yet ([BENCHMARKS.md](../../BENCHMARKS.md)).

## Pool limits

New allocations (sessions, imports, snapshots, promotions) are refused with
`pool_full` once thin pool data usage reaches `max_data_percent` (default 85)
or metadata usage reaches `max_metadata_percent` (default 75). Clients already
running keep writing. `diskora storage status` shows both numbers and whether
the pool is admitting. Plan to act well before either limit: delete snapshots,
retire versions, reset idle persistent clients, or extend the pool.

What happens when a thin pool actually runs out of data or metadata space
under active clients is a v0.3.0 fault test that has **not** been run.

## Recovery

The catalog records intent before every backend call: each object's name is
stored before the helper creates it, and its LVM UUID as soon as the helper
reports it. Live state (who is logged in, pool usage) is always read from the
helper.

At startup, `diskora-server` fails any job a previous process left running
(`interrupted`), then reconciles:

| Catalog says | Helper shows | Result |
| --- | --- | --- |
| provisioning / resetting | nothing | Removed: nothing was created, or the removal finished |
| any | the volume, UUID matches | Ready |
| any | a volume with that name and a different or unrecorded UUID | **unknown**, left in place |
| ready | no volume (export or not) | **unknown** |
| unknown, persistent or maintenance | nothing | Stays **unknown**: the client's data is gone, and an operator must say so |
| unknown, disposable | nothing | Removed |
| draft version, no job running | volume with matching UUID, or nothing | Volume removed, draft retired |

A client whose session is `unknown` does not boot (`503`) until an operator
recovers it:

```sh
diskora storage sessions
diskora storage reconcile                 # on demand; safe while jobs run
diskora storage recover <session-id> adopt    # record the UUID of the volume that has the session's name
diskora storage recover <session-id> forget   # mark it removed without touching the backend
diskora storage orphans                   # dsk-* volumes the catalog does not account for
```

Diskora never removes an orphan. Inspect it with `lvs -o+lv_uuid,lv_tags`
and remove it by hand if it is not needed.

## Uninstall

```sh
sudo systemctl disable --now diskora-server diskora-helper
sudo rm /etc/systemd/system/diskora-helper.service /usr/bin/diskora-helper
sudo systemctl daemon-reload
```

Stopping the helper leaves exports in configfs until reboot. To remove them
now, delete each `dsk-c-*` target with `targetcli` after its client is shut
down. The thin pool, its volumes and the catalog are operator data and are
kept. Remove them only on purpose (`lvremove diskora/pool`, `vgremove
diskora`).

## Not yet verified

Done in VMs (`tests/storage/rehearse.sh`, archived in
[evidence/storage-rehearsal-2026-11-28](evidence/storage-rehearsal-2026-11-28/)):
the helper against real LVM and LIO; Legacy and UEFI sanboot from private
volumes; verified detach; the writeback modes; a flushed guest write that
survives the next login with an unchanged base; snapshot and restore; the
writethrough read cache; BootStorm admission; SIGKILL of the helper and of
the server mid-import; a conflicting reset; and data exhaustion under active
clients.

These keep the v0.2.0 to v0.4.0 milestones open:

- The same on hardware, with real disks and an NVMe cache device.
- Physical Linux and Windows system-disk boot: three cold boots per profile
  and a guest write, flush and reboot check
  ([physical-boot.md](physical-boot.md)).
- End-to-end flush/FUA durability across a power loss.
- The remaining v0.3.0 fault tests: link loss, power loss, metadata
  exhaustion, and data exhaustion with the default queueing mode
  (`--errorwhenfull n`).
- VHD/VHDX variants checked offline, and the WIM procedure above.
- v0.4.0 measurements on named hardware ([BENCHMARKS.md](../../BENCHMARKS.md)).
