# Physical boot validation (v0.1.0, Task 5)

This guide covers the two physical runs that the v0.1.0 gate still needs:

1. **Linux diagnostic boot.** Three cold boots from the network on each physical
   reference client, including a BIOS client with a vendor PXE ROM.
2. **Windows 11 iSCSI feasibility.** One attempted system-disk boot of an
   installed Windows 11 from a disposable LIO target, with its outcome
   recorded as `passed`, `blocked`, or `unverified`.

VM results (`tests/boot/run.sh`, `tests/iscsi/rehearse.sh`) do not count
toward either. Label them separately in any write-up.

Use disposable lab clients, storage and segments only. Read
[network-boot.md](network-boot.md) first: this guide assumes its install
steps are done and that `diskora status` reports ready.

## Tools

| Tool | Use |
| --- | --- |
| `tests/physical/record.sh` | Per-run evidence. `env` records the server. `boot` captures one cold boot, asks the operator what happened, and checks the capture and the access log. `summary` prints the results table. |
| `tests/boot/pcap_dhcp.py` | Used by `record.sh`. Checks who issued the lease, the bootstrap/iPXE ordering, and the HTTP fetches. |
| `tests/iscsi/lio_lab.py` | Creates, inspects and removes disposable LIO targets named `iqn.2026-11.invalid.diskora:lab-<name>`, and renders the iPXE attach and sanboot scripts. |
| `tests/iscsi/rehearse.sh images DIR` | Builds the scratch LUN images for the physical attach check. |
| `docs/lab/templates/hardware-record.md` | Per-client record. `record.sh env` copies it into the run directory. |

The boot listener logs one `boot request` line per request: peer address,
path, status and bytes. On hardware without a serial console, that line ties
the client's leased address to the kernel and initrd it fetched.

## Part 1: Linux diagnostic, three cold boots

**Clients.** Cover at least these two profiles, three cold boots each:

| Profile | Why |
| --- | --- |
| UEFI client, firmware PXE (client-arch 7) | Firmware → TFTP `ipxe.efi` → iPXE. The common path. |
| BIOS/CSM client with the vendor's PXE ROM (client-arch 0) | Exercises `undionly.kpxe` over TFTP. VMs cannot do this, because QEMU's Legacy NIC ROM is already iPXE. |

Before each run:

- Remove the client's local OS disks, or disable them in firmware setup.
  Record which one you did. The test is only valid if nothing local can boot.
- Set the boot order so network boot comes first, or use the one-time boot menu.
- Record Secure Boot, TPM and IOMMU state in `hardware.md`. The Ubuntu
  `ipxe.efi` is not signed for Secure Boot, so UEFI clients need Secure Boot
  off. Signed boot is a v0.7.0 item.
- Check that the diagnostic kernel can drive the client's display. The payload
  prints `DISKORA_DIAG_READY` on `tty0`, which is the screen. The Ubuntu generic
  kernel has built-in EFI/VGA framebuffer consoles.

**Procedure.** On the lab server, from the repository checkout:

```sh
RUN=docs/lab/evidence/physical-$(date -u +%F)/<client-name>
sudo tests/physical/record.sh env "$RUN"            # then fill in $RUN/hardware.md

# First boot: discovery. The client gets the exit script and returns to firmware.
sudo tests/physical/record.sh boot "$RUN" discovery --discovery --mac <mac> --upstream-ip <dhcp-server>
diskora clients list
diskora clients enroll <id>
diskora clients assign <id> linux-diagnostic

for n in 1 2 3; do
  sudo tests/physical/record.sh boot "$RUN" cold-$n --mac <mac> --upstream-ip <dhcp-server>
done
tests/physical/record.sh summary "$RUN"
```

For each `boot`, power the client **fully off**, then on. A warm reboot does
not count. Press Enter once `DISKORA_DIAG_READY` is on the screen. Attach a
photo of the screen when asked, showing the marker and the hardware facts the
payload prints after it. In dedicated mode, leave out `--upstream-ip`.

`record.sh boot` marks a boot `passed` only if all three checks hold:

| Check | Source |
| --- | --- |
| The operator saw `DISKORA_DIAG_READY` | the prompt |
| Proxy mode: only the upstream server issued a lease, and Diskora assigned no address. Dedicated mode: Diskora issued the lease. iPXE never re-fetched the bootstrap, and the firmware never restarted DHCP after iPXE started. | `pcap_dhcp.py boot --diag` on the capture |
| The leased address fetched `kernel` and `initrd` with status 200 and the full byte counts | `boot request` lines in the `diskora-server` journal |

**Decision.** A profile qualifies for diagnostic network boot when its three
cold boots pass. A failed boot is evidence, not a retry: keep it in
`results.jsonl` with its note, fix the cause, and start a new set of three.

## Part 2: Windows 11 iSCSI feasibility

This is a manual experiment, not a supported Diskora feature. Diskora's
service does not manage iSCSI in v0.1.0, and the managed storage helper starts
in v0.2.0. The kit below only gives the experiment a disposable target with an
explicit ACL and CHAP, and iPXE scripts that match it.

**Prerequisites.**

- A licensed Windows 11 image and installation media.
- A UEFI client that meets the
  [Windows 11 requirements](https://learn.microsoft.com/en-us/windows/whats-new/windows-11-requirements),
  with local OS storage disabled.
- A disposable block device or LV of at least 64 GiB on the lab server.
- On the server: `python3-rtslib-fb`, and the `target_core_mod`,
  `target_core_iblock`, `target_core_file` and `iscsi_target_mod` kernel
  modules.
- The same commit's `iscsi-rehearsal` CI job passed. It runs the same target
  setup, ACL, CHAP and scripts in VMs, Legacy and UEFI, using scratch LUNs.

**Getting a script to the client.** `lio_lab.py ipxe` prints a script that
embeds the CHAP secret. Serve it only on the boot segment, from a directory
only root can read, and stop the server afterwards:

```sh
sudo install -d -m 0700 /root/diskora-lab-http
sudo python3 -m http.server 8081 --bind <boot_address> --directory /root/diskora-lab-http
```

On the client, let firmware PXE load Diskora's iPXE. Press **Ctrl-B** at
"Press Ctrl-B for the iPXE command line", then enter:

```
dhcp
chain http://<boot_address>:8081/<script>.ipxe
```

**CHAP.** Write a file with two lines, a user name and then a 12–16 character
secret (the Windows initiator rejects other lengths), and set its mode to 0600:

```sh
sudo install -m 0600 /dev/null /root/win11.chap
printf 'lab-win11\n%s\n' "$(head -c 12 /dev/urandom | base64 | tr -dc A-Za-z0-9 | head -c 14)" \
  | sudo tee /root/win11.chap >/dev/null
```

Pick an initiator IQN for the client, for example
`iqn.2026-11.invalid.diskora:client-<name>`, and use the same one in every
step.

### Step 1: scratch attach on the physical client

This confirms DHCP, iPXE, target login and firmware handoff on this hardware
before Windows is involved.

```sh
tests/iscsi/rehearse.sh images /var/lib/diskora/lab-scratch
sudo tests/iscsi/lio_lab.py create scratch --portal <boot_address> \
  --initiator <client-iqn> --file /var/lib/diskora/lab-scratch/uefi.img --size 64M \
  --chap-file /root/win11.chap
sudo tests/iscsi/lio_lab.py ipxe scratch --portal <boot_address> --initiator <client-iqn> \
  --chap-file /root/win11.chap --mode sanboot | sudo tee /root/diskora-lab-http/scratch.ipxe >/dev/null
```

Chain `scratch.ipxe` on the client. GRUB, loaded from the iSCSI disk, prints
`DISKORA_SAN_HANDOFF` and then `DISKORA_SAN_READY`, which it reads from a file
on that disk. While the screen shows them, run
`sudo tests/iscsi/lio_lab.py sessions scratch` and photograph the screen.
For a Legacy client, use `legacy.img` with `--size 16M` instead. Its boot
sector prints the same markers.

Then remove the target: `sudo tests/iscsi/lio_lab.py destroy scratch`.

### Step 2: Windows 11 system disk

```sh
sudo tests/iscsi/lio_lab.py create win11 --portal <boot_address> --initiator <client-iqn> \
  --block /dev/<vg>/<disposable-lv> --disposable --chap-file /root/win11.chap
for mode in attach sanboot; do
  sudo tests/iscsi/lio_lab.py ipxe win11 --portal <boot_address> --initiator <client-iqn> \
    --chap-file /root/win11.chap --mode $mode | sudo tee /root/diskora-lab-http/win11-$mode.ipxe >/dev/null
done
```

1. **Install.** Chain `win11-attach.ipxe`. It attaches the target as drive
   0x80, describes it to the OS by iBFT, keeps it attached, and exits to the
   next boot device. Boot the Windows 11 media from there. Record whether
   Setup lists the iSCSI disk, whether it needs a NIC driver loaded, and how
   far installation gets. If Setup cannot use the disk, record that stage. You
   may then try an image-based deployment onto the LUN instead, and record
   which path you used.
2. **Boot.** Power off. For each of three cold boots, chain
   `win11-sanboot.ipxe`, which runs `sanboot --keep` against the target.
3. **Verify after logon,** with local storage still disabled:
   - In PowerShell, run
     `Get-Disk | Format-Table Number, FriendlyName, BusType, IsBoot, IsSystem`.
     The system disk must show `BusType` `iSCSI`.
   - On the server, run `sudo tests/iscsi/lio_lab.py status win11`. The ACL's
     session must be `LOGGED_IN` after logon.
   - Write a file, shut down cleanly, cold boot again, and check that the file
     is still there.

**Outcome rules** (from the implementation plan):

| Outcome | When |
| --- | --- |
| `passed` | Three cold boots of the installed Windows from the remote system disk, with local OS storage disabled and storage still attached after OS startup |
| `blocked` | An attempted run with a reproducible failure. Name the last confirmed stage: DHCP, iPXE, target login, firmware handoff, Windows loader, or OS storage initialization |
| `unverified` | The hardware or the licensed image was not available. The v0.1.0 gate needs an attempted run, so this outcome does not close it |

Fill in the Windows section of `hardware.md` and copy the outcome into
`CHANGELOG.md`.

**Clean up:**

```sh
sudo tests/iscsi/lio_lab.py destroy win11     # keeps the LV; wipe or remove it yourself
sudo rm -rf /root/diskora-lab-http /root/win11.chap
```

`lio_lab.py` never writes the saved LIO configuration, so a lab target also
disappears when the server reboots.

## Evidence

Commit each run directory under `docs/lab/evidence/physical-<date>/`. It holds
`environment.txt`, `hardware.md`, `results.jsonl`, and one directory per boot
(`boot.pcap`, `pcap-check.txt`, `journal.txt`, `screen.*`). Before you commit:

- Check that no CHAP secret, admin token, license key or serial number
  appears in the run directory (`grep -ri` for the secret). The rendered iPXE
  scripts are not part of the evidence.
- Photos can show other screens or labels. Crop them to the client display.
