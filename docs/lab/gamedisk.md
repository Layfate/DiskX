# GameDisk and GameSync lab guide (toward v0.5.0)

GameDisk serves shared, versioned game libraries to diskless clients. Each
client gets private writes on top of a read-only base. GameSync stages game
updates as new versions, verifies them, and promotes them now, at a set time,
or back to an earlier version.

This guide assumes the system-disk setup in [storage.md](storage.md). Use
disposable disks only.

> **Status.** The rules below are tested against the in-memory backend
> (`apps/server/tests/games.rs`). They are also tested in VMs, on every push,
> by the `games` scenario of `tests/storage/rehearse.sh`. That scenario runs
> on a real LVM thin pool and LIO, with a host initiator logging in under
> each client's identity. **No Windows client, game launcher, or anti-cheat
> system has been tested.** No title is listed as compatible. See
> [Not yet verified](#not-yet-verified).

## How it fits together

```
game image "steam"        v1 (read-only base) ── v2 (thin snapshot of v1 + changed blocks)
                                  │ thin snapshot per client
client A export (target dsk-c-<session A>)        client B export (target dsk-c-<session B>)
  LUN 0  system disk  dsk-c-<session A>             LUN 0  system disk  dsk-c-<session B>
  LUN 1  game disk    dsk-g-<disk A>  (A's writes)  LUN 1  game disk    dsk-g-<disk B>  (B's writes)
```

- A **game image** is an image created with `--kind game`. Its versions are
  imported, validated, published, and retired like system images. They never
  boot on their own, and a system-disk assignment refuses them.
- A client is assigned games, each at a **LUN from 1 to 7**. LUN 0 is the
  system disk.
- On every system-disk boot, each assigned game gets a **game disk**. A game
  disk is a private writable thin snapshot of the game version. It is
  exported as that LUN of the client's own target, so one target carries
  every disk the client needs. The operating system's initiator already took
  over the boot session through the iBFT, so it sees the game disks with no
  initiator setup in the guest. Seeing the extra LUN from that session is
  verified with a Linux initiator in VMs. **It is not verified on Windows.**
- The base is never exported, so a client's writes cannot reach it or any
  other client.

## Preparing a game image

A game image is a whole disk, imported as RAW, VHD, or VHDX. WIM is refused
for games. A practical layout is one GPT disk with a single NTFS partition
that holds the game library.

1. Create the disk with **headroom**. On a thin pool, free space inside the
   disk costs nothing until it is written. An incremental update keeps the
   disk's size, so growing the library later means a new import.
2. Install the games on that disk from a maintenance client (see
   [Updater clients](#2-an-updater-client-maintenance-game-disk)), or on a
   separate machine and export the disk as VHDX or RAW.
3. Import, check, and publish it:

```sh
diskora images create steam --kind game
diskora images import steam /var/lib/diskora/import/steam.vhdx --format vhdx --note "Steam library 2026-11"
diskora images show steam
diskora images publish steam 1
```

**Drive letters.** Every client's game disk is a snapshot of the same base,
so every client sees the same disk signature or GPT GUIDs. Windows keeps
drive-letter assignments in the system image's registry, keyed by those IDs.
So a letter set once, in a maintenance session of the system image with the
game disk attached, should apply to every client. Versions made by
`images update` or `games promote` keep the IDs. A fresh import of a
recreated disk changes them. If Windows brings the disk up offline, check
the SAN policy in the system image (`diskpart` → `san`). **None of this has
been run on Windows yet. Record what you see** (see
[Recording compatibility](#recording-compatibility)).

## Assigning games

```sh
diskora games assign <client-id> steam --lun 1 --writeback disposable
diskora games assign <client-id> epic  --lun 2 --writeback persistent --version 3
diskora games list <client-id>
diskora games unassign <client-id> epic
```

| Mode | At boot | Writes |
| --- | --- | --- |
| `disposable` | A new game disk on the current version (published, or the pin) | Discarded at the next boot, after the LUN is unmapped |
| `persistent` | The existing game disk, on the version it was made from | Kept until `diskora games reset` or `diskora clients reset` |
| `maintenance` | An exclusive writable game disk (one per version) | Become a new version with `diskora games promote` |

The client must be enrolled. Game assignments take effect only on
`system-disk` boots. Assignments are refused for a system image, LUN 0 or
above 7, a LUN another game already uses on that client, or a pin that is
not a validated or published version.

### What the client gets

```
#!ipxe
echo Diskora: booting win11 v4 (persistent) for 52:54:00:aa:10:01
echo Diskora: game steam v2 (disposable) on LUN 1
echo Diskora: game epic v3 (persistent) on LUN 2
set initiator-iqn iqn.2026-11.invalid.diskora:client-525400aa1001
...
sanboot --keep iscsi:192.168.80.1::::iqn.2026-11.invalid.diskora:dsk-c-<session> || goto failed
```

A problem with one game never blocks the system disk. The game is skipped
and the script says why: `game steam has no published version`, `game steam
skipped: disk <id> needs recovery`, `game steam skipped: pool_full ...`. The
boot listener's log carries the same notes.

### Clients that are still running

**A client that is logged in keeps every LUN it has.** Publishing a new
version only moves the default for new game disks. A running client's game
disk stays on its version, and that version cannot be retired while the disk
exists.

Replacing a disposable game disk means unmapping its LUN. The helper refuses
to remove or remap a LUN while an initiator is logged in, and changes
nothing. If a client asks for a boot script while its previous session is
still logged in, it is told to wait and retry, as with system disks. Once the
session is gone (a reboot, or LIO's NOP-In timeout after a power-off), the
next boot gets a fresh game disk on the current version.

A `persistent` game disk keeps its version and data across boots. To move
it to the current version, reset it (with the client shut down):

```sh
diskora games reset <client-id> steam     # unmaps LUN, removes the game disk; next boot makes a new one
diskora clients reset <client-id>         # the system session and all game disks
```

Both refuse with `session_attached` while the client is logged in, and leave
everything in place.

## GameSync: staging, promotion and rollback

Each path below produces a **validated** version. A validated version is
staged: no client gets it until it is published. Every version is
read-only, carries its parent, and is checked by reading its BLAKE3 back from
storage.

### 1. An incremental update from a RAW file

```sh
diskora images update steam /var/lib/diskora/import/steam-2026-12.img --note "patch 1.0.1"
diskora images update steam /var/lib/diskora/import/steam-2026-12.img --from 2
```

Diskora makes the new version a thin snapshot of the published version (or
`--from`). The helper then compares the source with it in 64 KiB blocks and
writes **only the blocks that differ**. The unchanged blocks stay shared with
the parent in the thin pool, so an update costs the space of what changed.
After writing, the helper flushes the device, reads it back, and checks that
it matches the source. The job result reports `compared_bytes` and
`written_bytes`.

- The source must be RAW, inside an `import_dirs` directory, and exactly the
  parent's size. To use a VHD or VHDX, convert it first with
  `qemu-img convert -O raw`.
- A failed or cancelled update retires its draft and removes the draft's
  volume. The published pointer is never touched.

### 2. An updater client (maintenance game disk)

The **authorized updater** is a client an operator assigns a maintenance
game disk. It boots, the launcher updates the games on LUN 1, and then the
client shuts down:

```sh
diskora games assign <updater-id> steam --lun 1 --writeback maintenance
# boot the updater, let the launcher update, shut it down
diskora games promote <updater-id> steam --note "launcher update 2026-12-01"
```

`promote` first unmaps the LUN, which needs the updater logged out. It then
clones the game disk into a new validated version and removes the
maintenance disk. Only one maintenance game disk can exist per version.

### 3. A full import

`diskora images import steam <file>` makes a version that shares no blocks
with earlier ones. Use it when the disk's size or layout changes.

### Promotion, now or scheduled

```sh
diskora images publish steam 2                                 # now
diskora images publish steam 2 --at 2026-12-01T05:00:00+08:00  # scheduled
diskora jobs list
diskora jobs cancel <job-id>                                   # before it runs
```

A scheduled promotion is a durable job with a `not_before` time, normalized
to UTC. The time must be in the future and at most 366 days ahead. Workers
skip the job until it is due, and it survives a server restart. When it
runs, it reads the version's digest back from storage before moving the
pointer. Other jobs on the image run in the meantime.

### Rollback

```sh
diskora images rollback steam             # back to the version that was live before this one
diskora images rollback steam --version 1 # any version that was published before
diskora images show steam                 # versions, and the publication history
```

Every move of the published pointer is recorded in the image's publication
history: what moved, from where, by whom, and through which job. Rollback is
a publication, with the same digest check. Rolling back twice undoes the
first rollback. Running clients are unaffected either way. Disposable game
disks follow at their next boot.

### Retiring versions

A version stays in use while it is the published pointer, a live game disk's
version, or a game assignment's pin (as well as the system-image
references). `images retire` answers `409 version_in_use` and lists what
still references it.

## Recovery

`diskora storage reconcile` checks game disks against the helper, along with
sessions and snapshots. A game disk whose volume vanished, or has a different
UUID, becomes `unknown`. It is skipped at boot (the system disk still boots)
until an operator decides:

```sh
diskora games recover <game-disk-id> adopt    # record the UUID of the volume carrying its name
diskora games recover <game-disk-id> forget   # mark it removed; the next boot makes a new one
diskora storage orphans                       # volumes the catalog does not account for
```

## Local-OS hybrid mode: evaluation

Some titles may refuse to run from a network system disk, for example when
an anti-cheat driver or a launcher rejects the boot volume. **Hybrid mode**
would boot such a client's own local Windows, and attach only the game disk
from Diskora over iSCSI.

This was evaluated, not built, for 0.5.0:

- **What works already.** Game disks, versions, private writes, GameSync, and
  rollback do not depend on how the client booted.
- **What is missing.**
  - An export with a game disk at LUN 0 and no system disk.
  - A way to hand the local OS its per-client initiator name and CHAP secret.
    Today these reach the client only in its boot script. Putting them into a
    local Windows image by hand, as a persistent iSCSI favorite target, would
    put credentials in a place Diskora cannot rotate.
  - A trigger for "the client logged out", so a disposable game disk can be
    replaced. Without a network boot there is no boot request to hang it on.
- **Proposed path.** Build hybrid mode with the v0.6.0 Windows agent. The
  agent would hold scoped credentials, request a game-only export, log in
  with the Microsoft iSCSI initiator, and report logout. Until then, a title
  that fails diskless is recorded as such, with the last confirmed stage.
- **What to test first** when it exists: whether the title's anti-cheat
  accepts an iSCSI data disk when the system disk is local. Do not assume it
  does.

## Recording compatibility

Publish launcher and anti-cheat results only for tested titles and exact
configurations. Use [templates/game-compat.md](templates/game-compat.md), one
record per title, configuration, and run. Keep VM and physical results apart,
as for boots. A title that fails is recorded with what failed and the exact
message. That is a result too.

**Tested titles: none yet.**

## Not yet verified

Done in VMs (the `games` scenario of `tests/storage/rehearse.sh`, archived in
[evidence/gamedisk-rehearsal-2026-11-28](evidence/gamedisk-rehearsal-2026-11-28/)),
with a Linux host initiator logging in under each client's identity:

- LUN 1 holds the game base.
- A write lands only on the writer's game disk. The other client and the base
  are unchanged.
- An incremental update writes exactly the changed 1 MiB chunk.
- A logged-in client keeps its version after a publication and is told to
  retry.
- The next boot gets the new version.
- Rollback and a scheduled publication move the pointer.
- A reset removes the game disks and their LIO backstores.

These keep the v0.5.0 milestone open:

- Two physical clients with separate game writes, through Windows' own
  initiator after an iBFT boot, with the game disk seen as an extra LUN.
- A running physical client keeping its version across a publication, and
  getting the new one after a reboot.
- Drive-letter stability across clients and versions on Windows.
- Launcher and anti-cheat results for named titles
  ([templates/game-compat.md](templates/game-compat.md)).
- Hybrid mode beyond the evaluation above.
- Game-disk read performance under a boot storm, alongside the v0.4.0
  measurements ([BENCHMARKS.md](../../BENCHMARKS.md)).
