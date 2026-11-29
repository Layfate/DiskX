# Pilot report: <site code> (<start date> to <end date>)

Redact before committing: no MAC or IP addresses, hostnames, people's
names or anything else that identifies the site, unless the site agreed in
writing.

## Setup

| Item | Value |
| --- | --- |
| Diskora version (package and commit) | |
| Server: distribution, kernel, CPU, RAM | |
| Storage: devices, pool size, cache device | |
| Network: NICs, link speed, switch, mode (proxy / dedicated), VLANs | |
| Client models (one hardware record each) | |
| Client count at each stage | |
| Images and GameDisk titles (versions) | |
| Support-matrix status of each configuration used | |
| Fallback boot path, and when it was tested | |

## Workload

What the site did with the clients (opening hours, sessions per day,
games or applications), and how many boots happened in total.

## Results

| Measure | Value | How measured |
| --- | --- | --- |
| Boots attempted / succeeded | | access log, `diskora jobs`, site notes |
| Firmware-to-ready time, median and p95 | | |
| Simultaneous power-on: clients, all ready within | | |
| Lost or corrupted writes | | |
| Cross-client writes or base changes observed | | base digests before and after |
| Server idle memory and CPU | | |
| Pool data and metadata growth per day | | |
| Backups: succeeded / failed, restore rehearsal result | | |

## Incidents

One row per incident: date, symptom, what was done (including any
fallback), root cause if found, linked issue, and the support bundle file.

| Date | Symptom | Action | Cause | Issue |
| --- | --- | --- | --- | --- |

## Compatibility

Launchers, anti-cheat systems, and drivers that worked or failed, using
[game-compat.md](game-compat.md) for each title.

## Verdict

Did the pilot meet its stated goals? Open release blockers it found
(severity, issue):
