# System-disk storage rehearsal evidence: 2026-11-28

`tests/storage/rehearse.sh` produced these files in CI run 46167517306
(commit `967b612`), on a GitHub-hosted Ubuntu 24.04 runner with KVM (kernel
7.0.0-1020-azure, LVM 2.03.16, QEMU 8.2.2, open-iscsi 2.1.9; full versions in
`environment.txt`). `diskora-server` ran as an unprivileged user and
`diskora-helper` as root, against a 4 GiB LVM thin pool on a loop device and
the kernel's LIO target. A second loop device stood in for NVMe.

**These are VM results.** The clients boot scratch disks (an MBR stub and a
GRUB ESP), not an operating system. A loop device is not an NVMe tier, so the
timings say nothing about speed. They show that the helper's LVM and LIO
code, the control plane's rules and the boot path work on the real kernel
interfaces. They are not physical system-disk results.

| Scenario | Result |
| --- | --- |
| `helper` | A peer in the socket's group but not in `allowed_uids` got `forbidden`. A request naming `root` got `invalid_request` (`helper-forbidden.json`, `helper-invalid.json`). |
| `images` | RAW import and publish. Both bases are read-only (`Vri-a-tz--`), tagged `diskora`, and byte-equal to their sources. |
| `legacy` | SeaBIOS client, persistent. It sanbooted from its private thin snapshot, reached `DISKORA_SAN_READY` in 9 s, and was still logged in after the handoff. |
| `detach` | A reset while the client was logged in failed with `session_attached`. The volume, the export and the session were all kept (`detach-refused.txt`). After the session ended, the reset removed the volume and the export. |
| `uefi` | OVMF client, persistent. Native PXE, then `ipxe.efi`, then sanboot. GRUB read the marker from the volume's ESP: ready in 17 s. |
| `disposable` | Two boots got two volumes, and the first was removed. |
| `cache` | `cache_volume` attached in front of the pool's data. LVM reports segment type `cache`, mode `writethrough` (`lvs-cached.txt`). `lvconvert` accepted the pool itself as the target, and LVM placed the cache on `[pool_tdata]`. Over one boot the counters went from 0 to 80 reads, 71 hits and 9 misses, with 0 dirty blocks (`cache-after-boot.json`). That boot took 47 s against 9 s uncached; this run does not show why. After detach, the segment type is `linear` again, there were no dirty blocks, and data written while the cache was attached reads back from the pool. |
| `write` | A host initiator logged in as a client, using the CHAP credentials from that client's own boot script. It wrote and flushed 4 KiB, and the write is on the client's private volume. It is still there at the next login, and the base is unchanged. |
| `snapshot` | Snapshot, overwrite, restore: the restored session holds the snapshot's data. The replaced volume was removed and the base is unchanged. |
| `storm` | Three VMs powered on together with `max_booting = 2`. At most 2 were admitted at any sample. 4 requests were deferred, and all 3 reached ready (36, 15 and 15 s; the deferred client was the 36 s one). `storm-metrics.json` has the admission totals. |
| `admission` | With `max_data_percent` set below the real pool usage (0.39 %), a new session got `503` and nothing was created. |
| `kill-helper` | The helper was SIGKILLed mid-import. The job failed with `helper_unavailable`, the published pointer stayed at v1, the draft was retired, and reconciliation removed its volume once the helper was back. |
| `kill-server` | The server was SIGKILLed mid-import. At restart the job was `interrupted` and the draft was retired. The helper was still finishing the abandoned copy, so its volume was busy (see `server.log`); the next reconcile removed it. |
| `exhaustion` | Client A wrote 2 GiB, then client B wrote until the pool's data reached 100 %. B's `dd` got `Input/output error` (`exhaustion-dd.txt`). A's data (sha256 of its 2 GiB) and the base were unchanged, the pool reported `admitting: false`, and a new client got `503` with no session. Resetting B freed space (pool at 50.39 %). A could write again and the pool admitted again. The pool was set to `--errorwhenfull y` for this test. |

The files:

- `results.jsonl`: every checked step. `harness.log`: the timeline.
- `environment.txt`: versions and sha256 of the binaries and scratch images.
- `server.log`, `helper.log`: both services. The helper logs every request,
  and `target_ensure` is logged with `chap_user` only. No CHAP secret
  appears in any file here.
- `audit.txt`, `jobs.json`, `images.json`: the catalog's view at the end.
- `lvs-*.txt`, `lio-final.txt`, `dmesg.txt`: LVM, configfs and kernel state.
- `*.console.log`: client serial consoles.
- `helper.toml`, `diskora.toml`: the configuration used. The admin token
  file is not included.

Lab temp paths appear as `<lab-tmp>`. The CI run keeps the full artifacts for
30 days.
