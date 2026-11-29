# Qualification: performance, faults and soak (v0.9.0)

The v0.9.0 gate asks for:

- archived cold and warm boot results,
- a 168-hour soak,
- storage and power-loss results, and
- install, upgrade, rollback and uninstall evidence ([upgrade.md](upgrade.md#evidence)).

This page covers how each is produced, and what CI VMs can and cannot
stand in for. VM results are always labeled as VM results. They do not
replace the physical runs.

## Boot timing (cold and warm)

`tests/storage/rehearse.sh`, `boot-timing` scenario. One UEFI client boots
five times cold, then five times warm, through the full path: ProxyDHCP,
iPXE, the boot script, iSCSI sanboot, and GRUB from the LUN, until
`DISKORA_SAN_READY`.

- **Cold:** the server's page cache is dropped first (`echo 3 >
  /proc/sys/vm/drop_caches`). The pool, the base and the boot files then
  come from disk.
- **Warm:** back to back, with whatever the page cache holds.

Each run and each mode's summary (median, minimum, maximum) is a line in
`results.jsonl`. On lab hardware, run the same procedure with a real OS
image, measure firmware-to-desktop, and record the hardware as
[BENCHMARKS.md](../BENCHMARKS.md) requires. The plan targets under
30 seconds for a warm Windows boot. VM scratch images say nothing about
that.

## Faults

All in `tests/storage/rehearse.sh`, against real LVM thin and LIO:

| Scenario | What happens | What must hold |
| --- | --- | --- |
| `kill-helper`, `kill-server` | SIGKILL during a 1 GiB import | The published pointer is unchanged, the draft is retired, and reconciliation removes its volume |
| `link-loss` | The client's iSCSI traffic is dropped for 20 s, with a write pending | The write completes after the outage. The session is the same one. Both the earlier and the delayed write are on the volume |
| `client-power-loss` | The client vanishes without a logout | The target ends the session (NOP-In timeout), and the flushed write is on the volume. The next boot gets the same persistent volume and sees it |
| `power-loss` | Right after a flushed write, with unflushed writes in flight, the pool's PV switches to dm-flakey `drop_writes`: from that instant every write is acknowledged and lost. The server and helper are SIGKILLed, LIO is torn down, and the volume group is deactivated, as at a power cut. Then the PV's table goes back to linear | `thin_check` passes on the pool metadata. The pool activates as at boot. The flushed write is on the client's volume, and the base equals its source. The services start and settle the dead session, and the client boots onto its data again |
| `exhaustion` | Two clients write until the thin pool's data is full | The writer that runs out gets an I/O error. The other client's data and the base are unchanged, new boots are refused, and a reset recovers |

What the power-loss scenario does **not** cover:

- **Drive caches.** It models losing everything after one instant. A real
  power cut can also lose unflushed writes from before that instant, from
  volatile drive caches. The flushed write is the one that must survive
  either way. The initiator's view of the write cache (`write back` or
  `write through`) is recorded with the result.
- **The catalog.** The catalog lives on a different disk in the lab. Its
  durability is SQLite's (`synchronous = FULL`, WAL), and is not tested by
  cutting writes.
- **Physical hardware.** The physical power-loss test pulls the server's
  power during client writes, at least three times, and records the same
  checks. It is part of the gate and needs lab hardware.

## Soak

`SOAK_MINUTES=<n> tests/storage/rehearse.sh` sets up the same lab, then
repeats boot cycles until the time is up. Each cycle has three clients:

- a disposable UEFI client and a disposable Legacy client in VMs, both
  booted to ready, and
- a persistent client through the host initiator, which writes and flushes
  a new marker, then checks it on the volume.

All three are then stopped, and their sessions must end. Each cycle
appends one line to `soak.jsonl`, with:

- the server's and helper's RSS, open descriptors and CPU time,
- pool data and metadata usage,
- the catalog's size, and
- the count of Diskora volumes and of exports left behind.

`tests/soak/summarize.py` decides the result. Every cycle must succeed,
and the warm-up cycles are left out of the following comparisons:

| Check | Default limit |
| --- | --- |
| Memory: median RSS of the last tenth against the first tenth | at most 64 MiB growth |
| Open descriptors | at most 16 more |
| Pool data | back to the first sample, within 1 point |
| Diskora volumes | no more than at the start |
| Exports left after detach | none, ever |

Pass `--min-hours 168` for the gate run.

- **In CI:** the `soak` workflow (manual, `minutes` input, at most 300
  minutes on a hosted runner).
- **The 168-hour soak** runs on lab hardware or a dedicated VM host. Use
  the same command with `SOAK_MINUTES=10080`. Then run `summarize.py
  --min-hours 168`, and archive `soak.jsonl`, the summary and the
  environment under `docs/lab/evidence/soak-<date>/`.

## Results

[CHANGELOG.md](../CHANGELOG.md#evidence) holds the archived results, with
the CI run that produced each one.
