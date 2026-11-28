# Diskora benchmarks

This file records how Diskora is measured and what has been measured. A
number belongs here only with its raw runs, its exact setup, and its
conditions. VM results are labeled as VM results; they show that the
mechanism works and are not performance claims.

**Status: no qualifying results yet.** The v0.4.0 gate needs repeatable
improvements on named workloads, on named hardware, within memory and
durability limits, with the cache-disabled and cold-cache baselines
verified. The harness below is ready; the runs are not done.

## What is measured

| Question | Workload | Metrics |
| --- | --- | --- |
| Does the read cache help reads of the system disk? | `benchmarks/fio/system-disk-read.fio`: 4 KiB random reads at queue depth 1 and 32, then 1 MiB sequential reads, read-only | IOPS, MiB/s, p50/p95/p99 completion latency |
| Does BootStorm admission make a storm finish sooner? | N clients cold-booted together, with `max_booting` set to N (no admission) and then lower | Firmware-to-ready per client, time until the last client is ready, `storage metrics` wait and prepare percentiles |
| What does it cost? | The runs above | Server CPU and RAM, thin pool growth, cache blocks used |

## Method

From the implementation plan, "Benchmark method":

- **Record everything.** Diskora commit, server distribution and kernel, LVM
  and kernel module versions, CPU, RAM, the pool's disks and the cache
  device, NIC and link speed, switch, client hardware and firmware, client
  OS build, image version and digest, and every Diskora setting that
  differs from the defaults. `run-fio.sh` writes `environment.txt` for the
  client side; add the server side by hand to the result directory.
- **Same durability on both sides.** Diskora's cache is writethrough only,
  so a comparison against another product must use a mode that acknowledges
  writes only once they are on stable storage.
- **Cold and warm separately.** *Cold*: cache detached (`diskora storage
  cache detach`) or freshly attached (empty), the client freshly booted,
  and the server's page cache dropped (`sync; echo 3 >
  /proc/sys/vm/drop_caches`). *Warm*: the same workload run again with the
  cache attached and populated. LIO's iblock backstore reads with direct
  I/O, so the server's page cache does not serve client reads; the cold
  page-cache step only removes noise from other server activity.
- **At least five runs per condition.** Compare medians, never single
  runs. `summarize.py --compare` also reports whether every candidate run
  beat every baseline run.
- **Raw data stays.** Keep each `benchmarks/results/<label>/<timestamp>/`
  directory with the summary that cites it.

## Running the read workload

On a client booted from Diskora (Linux shown; on Windows use DiskSpd with the
same block sizes and queue depths), or on a host initiator logged in with a
client's identity as `tests/storage/rehearse.sh` does:

```sh
# baseline: no cache
diskora storage cache detach                      # on the server
sudo benchmarks/run-fio.sh --device /dev/sdX --label cache-off --runs 5

# cold cache: freshly attached, empty
diskora storage cache attach
sudo benchmarks/run-fio.sh --device /dev/sdX --label cache-cold --runs 1

# warm cache: the same reads again
sudo benchmarks/run-fio.sh --device /dev/sdX --label cache-warm --runs 5

benchmarks/summarize.py --compare benchmarks/results/cache-off/<ts> benchmarks/results/cache-warm/<ts>
diskora storage cache status                      # hit ratio and blocks used
```

dm-cache promotes blocks by how often they are read, not on first read, so
warming takes repeated reads of the same working set, and a single
sequential pass may not be promoted at all. Report the hit ratio with every
cached result.

## Running a boot storm

With N clients assigned `system-disk` and powered off:

1. Set `[storage.bootstorm] max_booting = N` (no admission), restart
   `diskora-server`, power all N on together, and record when each reaches
   its desktop or ready marker. Repeat five times.
2. Repeat with `max_booting` at N/2, N/4, … .
3. With each run, save `diskora --json storage metrics` (admission counts,
   wait and prepare percentiles) and the pool and cache status.

Compare the time until the last client is ready, and the median and p95
per-client firmware-to-ready time.

## Results

### VM rehearsal (mechanism only, not performance)

`tests/storage/rehearse.sh` runs in CI on GitHub's Ubuntu 24.04 runners with
a loop-device thin pool, a loop device standing in for NVMe, and QEMU
clients. Its `cache` and `storm` scenarios check that reads go through the
attached cache and that admission never lets more than `max_booting` clients
boot at once. Their timings are in each run's `results.jsonl` artifact. A
loop device on the runner's disk is not an NVMe tier, so these numbers say
nothing about speed-ups.

In the archived run ([evidence](docs/lab/evidence/storage-rehearsal-2026-11-28/)),
one Legacy boot through a freshly attached cache counted 71 read hits and
9 misses, and took 47 s against 9 s for the same scratch boot uncached. The
three-client storm with `max_booting = 2` finished in 15, 15 and 36 s, the
36 s client being the deferred one. Neither number is a performance result.

### Hardware

None yet.
