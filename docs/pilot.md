# Pilot guide (v0.9.0)

A pilot runs Diskora at a real site, such as a café, classroom or lab, with
the site's consent. The aim is evidence for the beta and RC gates:
representative workloads, failures seen in practice, and a recovery path
that has been tried. Pilots are opt-in. Telemetry stays off, and nothing
leaves the site unless the operator sends it.

Run a pilot only on configurations the [support matrix](support-matrix.md)
lists as **supported**, or as **VM-tested** with the site's informed
consent. Write down which one it is in the pilot report.

## Before day one

- **A way back that does not need Diskora.** Every pilot client keeps a
  bootable local disk, or the site can re-image one within the agreed
  time. Record the firmware boot order needed to fall back, and test it on
  one client.
- **Hardware records.** Fill in [the hardware record](lab/templates/hardware-record.md)
  for the server and each client model.
- **Backups.** Configure `[backup]` and a nightly `diskora backups create`
  (for example with a systemd timer). Copy sets off the server. Do one
  [restore rehearsal](operations.md#restore-onto-a-replacement-server)
  onto spare hardware or a VM before the pilot starts.
- **Someone on site** who can power-cycle clients and change the boot
  order, and a named contact at the site who can stop the pilot.
- **Licences.** The site supplies appropriately licensed Windows images
  and games. Diskora ships none.

## Install

Follow [upgrade.md](upgrade.md#install), then:

1. Configure storage, and enable the helper ([storage.md](lab/storage.md)).
2. Configure the boot segment in `proxy` mode on the site's existing DHCP
   network, or `dedicated` mode on an isolated segment the site approved
   ([network-boot.md](lab/network-boot.md)).
3. Check the dnsmasq preview, then enable `diskora-dnsmasq`.
4. `diskora doctor` must show no `fail` before any client boots.

## Rolling out

Move to the next stage only when the previous one ran a full working day
without an unexplained failure.

| Stage | Clients | Check before moving on |
| --- | --- | --- |
| 1 | One client, off-hours | Three cold boots, a guest write that survives a reboot, a reset, a snapshot restore |
| 2 | About five | A simultaneous power-on (BootStorm), `diskora doctor` clean, alerts reviewed |
| 3 | The pilot's full set | A normal working day; the nightly backup succeeded |
| 4 | Updates | One image or GameDisk update published while clients run; running clients keep their version until reboot |

## Every day

- Check `diskora doctor` and open alerts (dashboard, Alerts page). Set
  `alerts.webhook_url` to reach whoever is on call.
- Confirm last night's backup in `diskora backups list`.
- Keep note of anything clients saw, such as slow boots, retries, game
  launcher or anti-cheat problems, or lost writes. Attach a support bundle
  (`diskora doctor --bundle pilot-<date>.json`) when something goes wrong.
  The bundle holds no tokens or CHAP secrets.

## When something goes wrong

| Situation | Do this |
| --- | --- |
| Clients cannot boot and the cause is not clear | Stop network boot: `sudo systemctl stop diskora-dnsmasq`. Clients then fall back to their local boot path. Investigate with `diskora doctor` and `journalctl -u diskora-server -u diskora-helper`. |
| One client misbehaves | `diskora clients reset <id>` gives it a clean volume on its next boot (after verified detach). For a persistent client, snapshot first. |
| A bad image or game update | `diskora images rollback <image>` points it back at the version that was live before (game images too). Running clients keep their version until they reboot. |
| A Diskora upgrade misbehaves | [Roll back](upgrade.md#rollback): catalog first, then the older package. |
| The server's disk or the server itself fails | [Restore the latest backup set](operations.md#restore-onto-a-replacement-server) onto replacement hardware. Clients keep their enrollment and boot onto fresh private volumes. |
| The site wants to stop | Stop `diskora-dnsmasq`, set the fallback boot order on each client, then [uninstall](upgrade.md#uninstall) when the site agrees. |

## Ending the pilot

Fill in [the pilot report](lab/templates/pilot-report.md) and store it,
redacted, under `docs/lab/evidence/pilot-<site>-<date>/`. Remove MAC
addresses, IP addresses, hostnames and anything else that identifies the
site, unless the site agreed otherwise in writing.
