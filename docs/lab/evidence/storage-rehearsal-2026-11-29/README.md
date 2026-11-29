# Storage rehearsal evidence: 2026-11-29 (faults, timing, backup and restore)

`tests/storage/rehearse.sh` produced these files in CI run 46239902948
(commit `88ed368`), on a GitHub-hosted Ubuntu 24.04 runner with KVM (kernel
7.0.0-1018-aws, LVM 2.03.16, QEMU 8.2.2, dnsmasq 2.91; full versions in
`environment.txt`). All 53 checked steps passed, and none were skipped
(`results.jsonl`). The QEMU stderr logs are left out.

**These are VM results.** The clients boot scratch disks, not an operating
system. The pool is a loop device behind a device-mapper layer. The
timings show the boot path works and is repeatable. They say nothing
about speed on real hardware. Every scenario of the
[2026-11-28 run](../storage-rehearsal-2026-11-28/README.md) ran again and
passed. New in this run:

| Scenario | Result |
| --- | --- |
| `boot-timing` | UEFI client to `DISKORA_SAN_READY`. Five cold boots (server page cache dropped first): 16 s each. Five warm boots: 16 s each. |
| `degraded` | 43 s with 20 ms delay and 1% loss, and 105 s with 50 ms and 2%, against a 16 s clean baseline |
| `link-loss` | The host initiator's iSCSI traffic was dropped for 20 s with a flushed write pending. The write completed 25 s after the outage began. The session was the same one, and both markers are on the volume (`link-loss-session.txt`). |
| `client-power-loss` | The client vanished without a logout. The target ended the session after 45 s, and the flushed marker is on the volume. The next login got the same persistent volume and read the marker. |
| `power-loss` | After a flushed marker, with 4 MiB of unflushed writes in flight, the PV switched to dm-flakey `drop_writes`. The server and helper were SIGKILLed, LIO was torn down, and the VG was deactivated. After the table went back to linear, `thin_check` passed on the pool metadata (`powerloss-thin-check.txt`), and the pool activated. The marker was on the client's volume (initiator write cache: `write back`), and the base equals its source. The services restarted and settled the dead session, and the client logged in and read the marker. |
| `backup` | A set of 5 versions: 3.37 GB apparent, 84 MB allocated. Exports are sparse now (`backup-files.txt`). |
| `restore` | A tampered copy was refused by BLAKE3, with no catalog written. The restore job re-imported the bases byte-equal to their sources, and the restored UEFI client booted in 16 s. |

What the power-loss scenario does not cover is in
[docs/qualification.md](../../../qualification.md#faults). In short:
volatile drive caches, the catalog's own disk, and physical power.

No CHAP secret, token or password appears in any file here.
