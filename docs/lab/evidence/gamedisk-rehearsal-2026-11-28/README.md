# GameDisk and GameSync rehearsal evidence: 2026-11-28

The `games` scenario of `tests/storage/rehearse.sh` produced these files in
CI run 46171929957 (commit `a298000`). The run used a GitHub-hosted Ubuntu
24.04 runner with KVM, kernel 7.0.0-1020-azure, LVM 2.03.16 and open-iscsi
2.1.9. Full versions are in `environment.txt`, and `results.jsonl` holds all
30 steps of the run. `diskora-server` ran unprivileged and `diskora-helper`
ran as root, against a 4 GiB LVM thin pool on a loop device and the kernel's
LIO target. Temporary paths are shown as `<lab-tmp>`. No CHAP secret appears
in any file.

**These are VM-runner results with a Linux host initiator.** That initiator
logged in under each client's identity, using the credentials from the
client's own boot script. No Windows client and no game was involved. The
game image is 32 MiB of distinct 1 MiB chunks.

| Step | Result |
| --- | --- |
| `lun1-private-write` | Client A's export had `lun_0` and `lun_1` (`games-luns.txt`). LUN 1 read back byte-equal to the game base. A's flushed write landed on A's game disk, and the base was unchanged. |
| `clients-isolated` | Client B's LUN 1 was the clean base, with none of A's write. |
| `staged-incremental-update` | `images update` from a source with one changed 1 MiB chunk. It compared 33554432 bytes and wrote 1048576 (`games-update.json`). Version 2 is a read-only thin snapshot of version 1 (`games-lvs-update.txt`) and is byte-equal to its source. Version 1 was unchanged. |
| `running-client-keeps-version` | Version 2 was published while B was logged in, and B's LUN 1 still read version 1's chunk. B's boot request got a retry script, because the helper refused to remap the LUN while B was logged in (`games-retry.ipxe`). |
| `next-boot-gets-new-version` | A's next login got a fresh disposable game disk, byte-equal to version 2. A's old game disk was removed. |
| `rollback` | `images rollback` returned the pointer to version 1, and A's next login read version 1. |
| `scheduled-promotion` | `images publish game 2 --at <now + 6 s>` was queued with `not_before`, did not run early, and then moved the pointer (`games-scheduled.json`). The image's publication history is in `games-image.json`. |
| `reset-removes-game-disks` | `clients reset` on both clients removed their game disks. No `dsk-g-*` backstore was left in LIO. |
