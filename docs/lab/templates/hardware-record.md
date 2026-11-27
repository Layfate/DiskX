# Physical boot record: <client name>

One file per client per run. Fill in every field. Write `unknown` rather than
leaving a field blank, and `n/a` only where the field cannot apply. Keep
serial numbers, asset tags, and license keys out of this file.

## Run

| Field | Value |
| --- | --- |
| Date (UTC) | |
| Operator | |
| Diskora commit | `git rev-parse HEAD` on the server |
| Run directory | `tests/physical/record.sh env <dir>` |
| Profile under test | `linux-diagnostic` / `windows-11-iscsi` |

## Server

`environment.txt` in the run directory holds the server's distribution,
kernel, dnsmasq, NIC driver and digests. Record here only what that file
cannot show.

| Field | Value |
| --- | --- |
| Board / model | |
| Boot NIC (model, link speed) | |
| Storage under LIO (device, filesystem or LV) | |

## Client

| Field | Value |
| --- | --- |
| Vendor and model | |
| Board and firmware version | |
| Boot mode | UEFI / Legacy (CSM) |
| PXE implementation | firmware vendor PXE ROM / iPXE / other (name and version as shown at boot) |
| Boot NIC (model, MAC) | |
| CPU, RAM | |
| Secure Boot | off / on (state as shown in firmware setup) |
| TPM | absent / 1.2 / 2.0, enabled or disabled |
| IOMMU / VT-d, DMA protection | |
| Local OS storage | removed / disabled in firmware (how) |

## Topology

| Field | Value |
| --- | --- |
| Boot segment (subnet, VLAN) | |
| DHCP mode | proxy (upstream server: address, product) / dedicated |
| Switch (model, port, STP/portfast) | |
| Other hosts on the segment | |
| Storage segment (Windows run) | same as boot / separate (subnet) |

## Results

Paste `tests/physical/record.sh summary <dir>` here, then add notes per boot:
what was on screen, timings that felt wrong, retries, and anything you changed
between boots (there should be nothing).

## Windows 11 iSCSI outcome (Windows run only)

| Field | Value |
| --- | --- |
| Outcome | passed / blocked / unverified |
| Windows edition and build | |
| Deployment path | Setup onto iSCSI disk / image applied to LUN |
| Last confirmed stage | DHCP / iPXE / target login / firmware handoff / Windows loader / OS storage initialization / desktop |
| Evidence of the stage | photo, `lio_lab.py status` output, journal lines |
| iBFT seen by Windows | yes (how checked) / no / unknown |
| Disk Windows booted from | `Get-Disk` BusType and number, with local storage disabled |
| Storage attached after logon | `lio_lab.py sessions` output, after logon |
| Reproduction | the exact steps that reach the last stage |
