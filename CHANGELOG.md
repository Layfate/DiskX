# Changelog

All notable changes to Diskora. Versions follow [Semantic Versioning](https://semver.org/).
Each release records the evidence behind its gate. Untested paths are not claimed.

## [Unreleased] (toward 0.1.0)

### Added

- **Task 1: service and validated configuration.** Typed TOML config, with boot
  disabled by default. Validation rejects: a blank or invalid interface; an
  out-of-subnet or reserved boot address; dedicated DHCP without
  `allow_dedicated_dhcp = true`; an out-of-subnet, reversed, or overlapping
  lease range; a lease range outside dedicated mode; a non-loopback admin
  listener; and unknown keys. `diskora config check` validates without
  starting anything. `diskora-server` validates before binding and shuts down
  cleanly on SIGINT or SIGTERM.
- **Task 2: enrollment and operator access.** SQLite catalog
  (`migrations/0001_clients.sql`) with a unique normalized MAC and CHECK
  constraints on state and assignment. Discovery is a single atomic upsert.
  The bearer-token admin API reads its token from a restricted file (0600 is
  enforced on Unix). CLI commands: `status`, `clients list|enroll|assign`.
- **Task 3: boot policy and diagnostic payload.** The boot listener serves
  iPXE scripts. Unknown and unassigned clients get an exit script, and only
  an enrolled client assigned `linux-diagnostic` gets the payload. The kernel
  and initramfs are pinned by SHA-256 and served from verified in-memory
  bytes. A checksum mismatch keeps the boot listener down and makes
  readiness return `503`. `boot/diagnostic/build.sh` builds a reproducible
  busybox initramfs that prints `DISKORA_DIAG_READY`.

- **Task 4: isolated UEFI and Legacy PXE.**
  - `diskora boot dnsmasq-config` renders a read-only preview of a
    self-contained dnsmasq config. It covers ProxyDHCP via `pxe-service`, or
    dedicated DHCP via `dhcp-boot`. iPXE is tagged by option 175 or user class
    `iPXE`, and every bootstrap rule is `tag:!ipxe`. It binds to one
    interface, disables DNS, and uses `leasefile-ro` in proxy mode.
  - New `[boot]` keys: `tftp_root`, `lease_file`, and
    `bootstrap.{bios,efi_x86_64}`.
  - `GET /boot/v1/entry.ipxe` chains by `${netX/mac}`.
  - systemd units for `diskora-server` and a separate `diskora-dnsmasq`
    instance.
  - `docs/lab/network-boot.md` covers install, capture points, expected
    responses, and uninstall.
  - `tests/boot/run.sh` is a network-namespace lab: upstream DHCP, a
    competing segment, an isolated dedicated segment, and OVMF/SeaBIOS QEMU
    clients. `tests/boot/pcap_dhcp.py` checks every boot from packet
    captures and has 16 unit tests.

- **Task 5 preparation: physical runs and the Windows iSCSI experiment.**
  Nothing here is physical evidence yet.
  - The boot listener logs every request as `boot request`, with peer,
    path, status and bytes. On hardware without a serial console, this ties a
    client's lease to the artifacts it fetched.
  - `docs/lab/physical-boot.md` covers the Linux three-cold-boot procedure
    (UEFI, and BIOS with a vendor PXE ROM) and the Windows 11 iSCSI
    feasibility procedure, which starts with a scratch attach on the same
    client. It also gives the outcome rules and the evidence and redaction
    steps. `docs/lab/templates/hardware-record.md` is the per-client record.
  - `tests/physical/record.sh` records the server environment. For each
    physical boot it takes a packet capture and the operator's verdict, then
    checks them with `pcap_dhcp.py` and the access log
    (`artifacts_served.py`). It prints a summary table.
  - `tests/iscsi/lio_lab.py` creates, inspects and destroys disposable LIO
    targets. They use explicit ACLs only, optional CHAP with 12–16 character
    secrets, and either write-through fileio or a block device the operator
    confirms is disposable. The tool never writes the saved LIO
    configuration. It also renders iPXE `sanhook`/`sanboot` scripts.
  - `tests/iscsi/rehearse.sh` rehearses that storage path in VMs with
    scratch LUNs, and runs in CI.

### Evidence

- Unit and integration tests pass on Windows 11 (dev host, Rust 1.100.0)
  and on Ubuntu 24.04 in CI: 12 unit tests, 7 `startup`, 7 `enrollment`,
  7 `boot_policy`, 1 `access_log`, and 2 CLI end-to-end tests. Python
  checks: 16 pcap analyzer tests, 13 lab-tool tests (`lio_lab.py` and
  `mkscratch.py`) and 6 `artifacts_served.py` tests. A mutation check, in which six
  key rules were broken on purpose, made the matching suite fail each time.
  `cargo fmt --check`, `clippy -D warnings`, and `shellcheck` are clean. The
  diagnostic initramfs builds byte-identically twice.
- **VM boot harness, all passing**
  ([evidence](docs/lab/evidence/vm-2026-11-26/)): CI run 45813321003 on
  GitHub Ubuntu 24.04 with KVM, using QEMU 8.2.2, OVMF 2024.02, SeaBIOS
  1.16.3, iPXE 1.21.1+git-20220113, and dnsmasq 2.91. Binary digests are in
  each `environment.txt`.

  | Scenario | Result |
  | --- | --- |
  | Proxy, UEFI (client-arch 7) | Bounded failure with boot disabled: upstream offered, the client was never cataloged, and Diskora sent nothing. Discovery returned the exit script. Enrolled and assigned through the CLI. 3/3 cold boots reached `DISKORA_DIAG_READY` in 20 s each. One `ipxe.efi` bootstrap per boot (tsize probe + download), and none after iPXE started. |
  | Proxy, Legacy (client-arch 0) | Same steps. 3/3 cold boots, 10–11 s each. |
  | Dedicated, UEFI + Legacy | Leases came only from Diskora, inside `lease_range`. Boots took 18 s and 10 s. Segments A and B stayed silent. |
  | Competing segment B | Every lease came from B's own DHCP server. Diskora's interface on B sent no DHCP, TFTP or HTTP. The stranger client was never cataloged. |

- **iSCSI sanboot rehearsal, all passing**
  ([evidence](docs/lab/evidence/iscsi-rehearsal-2026-11-27/)): CI run
  45981272732 on GitHub Ubuntu 24.04 with KVM, using kernel 7.0.0-1020-azure
  LIO, python3-rtslib-fb 2.1.74, and the same QEMU, OVMF, SeaBIOS and iPXE
  as above. These are scratch LUNs in VMs, not a Windows or physical result.

  | Scenario | Result |
  | --- | --- |
  | ACL denial | An initiator not in the ACL was refused ("not authorized to access iSCSI target portal group"). There was no session and no handoff. |
  | CHAP denial | The right IQN with a wrong secret got "Login negotiation failed". There was no session and no handoff. |
  | Legacy sanboot | MBR from the LUN, then an INT 13h read of LBA 1 after the handoff printed `DISKORA_SAN_READY` in 13 s. The session was still logged in afterwards. |
  | UEFI sanboot | Firmware PXE → `ipxe.efi` → `sanboot`. GRUB from the LUN's ESP read the marker file in 20 s. The session was still logged in afterwards. |

- **Observed protocol detail:** in proxy mode, both firmware and iPXE get
  their boot file in dnsmasq's UDP 4011 boot-server ACK. That ACK echoes the
  address the upstream server granted, and the analyzer treats it as an echo,
  not an allocation, only under that exact condition.
- **VM limits:** QEMU's Legacy NIC ROM is itself iPXE, so the
  `undionly.kpxe` TFTP bootstrap is not exercised in VMs. VM results are not
  physical results.

### v0.1.0 gate: not passed

Outstanding:

- Task 5: three physical Linux cold boots, including a BIOS client with a
  vendor PXE ROM, and a recorded Windows 11 iSCSI outcome. These need lab
  hardware and a licensed Windows 11 image. Follow
  [docs/lab/physical-boot.md](docs/lab/physical-boot.md).
