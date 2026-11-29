# Hardware and boot support matrix

What each configuration has actually been tested on. A line is only
**supported** once it has physical evidence recorded with
[docs/lab/templates/hardware-record.md](lab/templates/hardware-record.md).
VM results are kept separate.

| Status | Meaning |
| --- | --- |
| **supported** | Passed its gate on recorded physical hardware. |
| **VM-tested** | Passes repeatably in CI VMs (QEMU/KVM, OVMF, SeaBIOS). No physical evidence yet. |
| **experimental** | Implemented and unit-tested. Not exercised end to end. |
| **unsupported** | Known not to work, or deliberately not offered. |

As of this revision **no line is supported**, because no physical run has
been recorded. That is the open v0.1.0 gate.

## Server

| Configuration | Status | Evidence |
| --- | --- | --- |
| Ubuntu 24.04 LTS x86-64, kernel 6.8+/7.0 Azure, LVM 2.03.16, LIO (`target_core_mod`), dnsmasq 2.90+ | VM-tested | CI runners: boot harness, iSCSI and storage rehearsals |
| Other systemd Linux distributions | experimental | Same components; not run |
| Windows as a storage server | unsupported | Post-1.0 candidate. Windows is a development host only. |

## Client boot paths

| Path | Firmware | Status | Evidence and limits |
| --- | --- | --- | --- |
| ProxyDHCP → `ipxe.efi` → HTTP script | UEFI x86-64 (client-arch 7/9) | VM-tested | OVMF 2024.02, 3/3 cold boots to the diagnostic payload |
| ProxyDHCP → iPXE NIC ROM → HTTP script | Legacy BIOS with iPXE ROM | VM-tested | SeaBIOS with QEMU's iPXE ROM |
| ProxyDHCP → `undionly.kpxe` → HTTP script | Legacy BIOS with vendor PXE ROM | experimental | Not exercised in VMs (QEMU's ROM is already iPXE). Needs a physical BIOS client. |
| Dedicated DHCP, UEFI and Legacy | as above | VM-tested | Isolated segment; leases only from Diskora |
| Secure Boot: shim → GRUB → signed kernel, diagnostic profile | UEFI x86-64, Secure Boot enforced, Microsoft UEFI CA | VM-tested (dedicated DHCP) | Unsigned iPXE and an unsigned kernel are refused. ProxyDHCP on this path has not been run. |
| Secure Boot with iPXE (signed, shim-loaded) | UEFI Secure Boot | unsupported (untested) | No signed iPXE in the tested distribution |
| HTTP boot (UEFI native) | UEFI | unsupported | Not offered |
| IPv6 PXE | any | unsupported | Not offered |
| ARM64 clients | any | unsupported | No bootstrap configured |

## System disks (iSCSI)

| Configuration | Status | Evidence and limits |
| --- | --- | --- |
| iPXE `sanboot` of a scratch LUN, Legacy and UEFI | VM-tested | iSCSI rehearsal, with ACL and CHAP refusal |
| iPXE `sanboot` of a private thin snapshot, from Diskora's own scripts | VM-tested | Storage rehearsal: Legacy 9 s, UEFI 17 s to the marker, still logged in after handoff |
| Linux OS installed on the system disk | experimental | Not booted to an OS yet |
| Windows 11 on the system disk (iBFT handoff) | experimental | The v0.1.0 Windows feasibility run is outstanding |
| Game disks as LUNs 1–7 | VM-tested | Seen by a Linux initiator. No Windows client or game tested. |
| Read cache (dm-cache, writethrough) | VM-tested | Attach, hit and miss counters, detach |

## Network

| Configuration | Status |
| --- | --- |
| One boot segment, ProxyDHCP alongside an existing DHCP server | VM-tested |
| Competing DHCP on another segment (Diskora silent there) | VM-tested |
| Dedicated DHCP on an isolated segment | VM-tested |
| Several boot segments and VLANs | See v0.8.0 below |
| Wake-on-LAN | experimental (the packet format is unit-tested; no real NIC) |

## Management

| Component | Status | Evidence |
| --- | --- | --- |
| Dashboard in Chromium (desktop) | VM-tested equivalent | Playwright against the devserver, with an axe scan |
| Dashboard in Firefox or Safari | experimental | Not run |
| Desktop app on Windows 11 (WebView2) | experimental | Builds; not driven |
| Desktop app on Ubuntu 24.04 (WebKitGTK 4.1) | experimental | `.deb` built in CI; not driven |
| Agent on Linux (systemd) | experimental | Integration-tested on loopback |
| Agent on Windows 10/11 (Task Scheduler as SYSTEM) | experimental | Compiles; not run on a client |
| TLS admin and agent listeners | VM-tested equivalent | Integration tests with self-signed certificates; CLI over HTTPS |

## Packaging and lifecycle

| Configuration | Status | Evidence |
| --- | --- | --- |
| `.deb` packages on Ubuntu 24.04 LTS x86-64: install, upgrade, rollback, remove, reinstall, purge | VM-tested | CI `package` job, `tests/package/lifecycle.sh` under the runner's systemd ([upgrade.md](upgrade.md#evidence)) |
| Upgrade from the last v0.7.0 commit (catalog schema 4) to the current tree | VM-tested | Same job |
| Binary tarball on other systemd distributions | experimental | Assembled by `packaging/release.sh`; not installed anywhere |
| Downgrade without rolling the catalog back | unsupported | Refused by design: the older server does not start, and the catalog is unchanged |

## Security features on real hardware

TPM measurements, DMA protection, IOMMU state, and the firmware's own
Secure Boot database contents are recorded per physical run in the hardware
record. None has been recorded yet. Anti-cheat compatibility is per title,
in [docs/lab/templates/game-compat.md](lab/templates/game-compat.md), and
none has been tested.

## Adding a line

1. Run the procedure in [docs/lab/physical-boot.md](lab/physical-boot.md)
   on the hardware, and fill in a hardware record.
2. Archive the redacted evidence under `docs/lab/evidence/`.
3. Change the line's status here, linking the record. Note the exact
   firmware version, NIC and driver, and OS build.
