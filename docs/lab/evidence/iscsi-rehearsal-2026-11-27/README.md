# iSCSI sanboot rehearsal evidence: 2026-11-27

`tests/iscsi/rehearse.sh` produced these files in CI run 45981272732 (commit
`40cd56f`), on a GitHub-hosted Ubuntu 24.04 runner with KVM (kernel
7.0.0-1020-azure). **These are VM results with scratch LUNs. They are not a
Windows result and not a physical result.** They show that the lab kit
(`lio_lab.py` targets, ACL, CHAP and iPXE scripts) carries a firmware handoff,
so the physical Windows 11 experiment starts from a known-good storage setup.

| Scenario | Result |
| --- | --- |
| `acl-deny` | A client whose initiator IQN is not in the ACL fetched its script, and LIO refused the login: `iSCSI Initiator Node: iqn.2026-11.invalid.diskora:client-stranger is not authorized to access iSCSI target portal group: 1` (`dmesg-iscsi.txt`). There was no session and no handoff during the 60 s window. |
| `chap-deny` | The correct IQN with a wrong CHAP secret got `iSCSI Login negotiation failed`. There was no session and no handoff. |
| `legacy` | SeaBIOS with QEMU's iPXE ROM ran `sanboot --keep`. The MBR from the LUN printed `DISKORA_SAN_HANDOFF`, read LBA 1 over INT 13h, and printed the `DISKORA_SAN_READY` stored there. Ready in 13 s. The initiator was still `LOGGED_IN` after the handoff. |
| `uefi` | OVMF native PXE loaded `ipxe.efi` over TFTP, then iPXE ran `sanboot --keep` (`Registered SAN device 0x80`). GRUB from the LUN's ESP printed `DISKORA_SAN_HANDOFF`, then printed `DISKORA_SAN_READY` from a file on that ESP. Ready in 20 s. The initiator was still `LOGGED_IN` after the handoff. |

The files:

- `results.jsonl`: every checked step.
- `environment.txt`: package versions, kernel modules, and sha256 of firmware, bootstraps and scratch images.
- `harness.log`: the timeline.
- `*.create.json`, `*.session-status.json`, `*.final-status.json`: `lio_lab.py` status output. It never contains the CHAP secret.
- `c-*.ipxe`: the scripts each client ran, with `set password` redacted.
- `dnsmasq.conf`, `dnsmasq.log`, `dnsmasq.leases`, `http.log`: DHCP, TFTP and HTTP for the rehearsal segment.
- `legacy.console.log`, `uefi.console.log`: serial consoles. The deny scenarios have no console output, because the Legacy iPXE ROM does not write to serial. Their evidence is `http.log` and `dmesg-iscsi.txt`.

Lab temp paths appear as `<lab-tmp>`. The CI run keeps the full artifacts for
30 days.
