# VM boot evidence: 2026-11-26

Produced by `tests/boot/run.sh` in CI run 45813321003 (commit `880882c`), on a GitHub-hosted Ubuntu 24.04 runner with
KVM. **These are VM results, not physical results.**

| Folder | Scenario |
| --- | --- |
| `uefi/` | ProxyDHCP, OVMF with firmware-native PXE (NIC option ROM disabled), 3 cold diagnostic boots |
| `legacy/` | ProxyDHCP, SeaBIOS with QEMU's iPXE NIC ROM, 3 cold diagnostic boots |
| `dedicated/` | Dedicated DHCP on an isolated segment, one UEFI and one Legacy client |

Each folder contains:

- `results.jsonl`: every checked step, with the per-boot packet facts.
- `environment.txt`: host, packages, and sha256 of firmware, bootstraps, payload, and binaries.
- `harness.log`: the timeline.
- Per scenario: the rendered `dnsmasq.conf`, `dnsmasq --test` output, Diskora configs, and console excerpts showing the firmware → iPXE → `DISKORA_DIAG_READY` path.

Lab temp paths are shown as `<lab-tmp>` and the checkout path as `<repo>`.
The full artifacts, including packet captures and complete consoles, are
attached to the CI run and kept for 30 days.
