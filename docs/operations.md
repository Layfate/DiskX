# Operations: segments and VLANs, alerts, backup and restore (v0.8.0)

This covers boot segments on several NICs or VLANs, health alerts, backup
sets and restore, and what has been measured about QoS and degraded links.
Status, briefly: every feature here passes in CI VMs or against the
in-memory backend. Nothing has been run on physical hardware.

## Boot segments and VLANs

The `[boot]` section is the primary segment. Further segments are listed
under `[[boot.segments]]`. Each has its own interface, subnet and boot
address, and its own boot listener on `boot_address:http_port`. All
segments share the TFTP root, the bootstraps, the HTTP port, the lease
file, the catalog and storage.

```toml
[boot]
mode = "proxy"
interface = "enp3s0"
subnet = "192.168.50.0/24"
boot_address = "192.168.50.10"

[[boot.segments]]
name = "lab-vlan20"
mode = "dedicated"
interface = "enp3s0.20"          # create VLAN interfaces with your network tooling
vlan = 20                         # recorded and shown; Diskora does not create it
subnet = "192.168.80.0/24"
boot_address = "192.168.80.10"
allow_dedicated_dhcp = true
lease_range = { start = "192.168.80.100", end = "192.168.80.150" }
```

- Each segment is validated with the same rules as the primary. Across
  segments, names, interfaces and boot addresses must be unique, and
  subnets must not overlap.
- `diskora boot dnsmasq-config` renders one dnsmasq configuration for all
  segments. Requests are tagged by the range they arrive on (`seg-<name>`),
  and every boot rule carries the tag, so a segment only hands out its own
  boot listener's address.
- With a single segment, the output is exactly what earlier releases
  rendered.
- A boot script always points at the listener that served it.
- Wake-on-LAN goes out on every segment, because a client's segment is not
  recorded. Only the matching NIC reacts.
- One storage portal serves all segments. Route or bridge the storage
  network accordingly.

The `vlan` scenario of `tests/boot/run.sh` checks this in VMs. It uses a
VLAN-filtering bridge, with the server on a trunk port carrying VLANs 20
and 30, and a UEFI client and a Legacy client on access ports, one per
VLAN. It checks that:

- each client's lease came from its own VLAN's range,
- each client reached `DISKORA_DIAG_READY` through its own VLAN's boot
  listener, and
- the untagged segment stayed silent.

## Health alerts

Every `alerts.interval_seconds` (default 60), the server runs the
[Doctor](management.md#diskora-doctor) checks:

- A check that turns `warn` or `fail` opens an alert keyed by the check's
  ID. At most one alert per key is open at a time.
- While the problem lasts, the alert keeps its latest severity and summary.
- When the check passes again, the alert is resolved. A recurrence opens a
  new one.
- `diskora alerts ack <id>`, or the dashboard's Alerts page (operator role),
  records who has seen an alert. It stays open until the problem is fixed.
- Openings, acknowledgements and resolutions are `alert` events.

With `alerts.webhook_url` set, openings and resolutions are POSTed as JSON:

```json
{ "source": "diskora", "event": "opened",
  "alert": { "id": "…", "key": "storage.pool.data", "severity": "warn",
             "summary": "80.2% used, near the 85.0% limit", "remedy": "…", "opened_at": "…" } }
```

Delivery is best effort: three attempts, five seconds each, and it never
delays evaluation. HTTPS uses the operating system's trust store, or only
`alerts.webhook_ca_file` when that is set.

```toml
[alerts]
interval_seconds = 60
webhook_url = "https://chat.example.lan/hooks/diskora"
# webhook_ca_file = "/etc/diskora/hooks-ca.pem"
```

## Backup and restore

### What a backup set holds

Each file in a set is named `diskora-<UTC stamp>-<id>.*`, in `backup.dir`:

| File | Contents |
| --- | --- |
| `.catalog.db` | A consistent copy of the catalog (`VACUUM INTO`, taken at one instant) |
| `.<version id>.raw` | Each validated or published image version, exported by the helper. The export is checked against the version's recorded BLAKE3. |
| `.manifest.json` | The set's ID and time, the catalog's SHA-256, and each version's image, number, size, BLAKE3 and file. It is written last, so a set without one is incomplete. |

The set does not hold client private volumes (persistent writes), snapshots
or game disks. After a restore, each client starts from its assigned image
on its next boot.

Restored versions are full copies. Versions that shared blocks with a
parent (incremental game updates) no longer do.

### Setup

```toml
[backup]
dir = "/var/lib/diskora/backups"
max_age_hours = 26          # Doctor (and so an alert) warns after this
```

The directory must also be:

- in the helper's `export_dirs` (and, on the server you restore to, its
  `import_dirs`), and
- writable by the server's user: `install -d -m 0770 -o root -g diskora
  /var/lib/diskora/backups`.

The helper creates image files `0640`, group-owned by its `socket_gid`, so
the server can read them back.

```sh
diskora backups create         # admin; a durable job, also on the dashboard's Backups page
diskora backups list
```

Schedule it, for example with a systemd timer that runs `diskora backups
create` nightly. Copy finished sets (all files with one prefix) to
independent storage.

### Restore onto a replacement server

1. Install Diskora, and configure `[storage]`, the helper and a thin pool
   as for a new server. Copy the backup set into a directory listed in the
   helper's `import_dirs`.
2. With `diskora-server` stopped and no catalog at `catalog.path`, run as
   the server's user:

   ```sh
   sudo -u diskora diskora-server --config /etc/diskora/diskora.toml \
       restore --from /var/lib/diskora/backups/diskora-…manifest.json
   ```

   Every file is verified before anything is written: the catalog's
   SHA-256, and each image file's length and BLAKE3. A mismatch refuses the
   restore. The catalog is then installed and migrated forward. Sessions,
   game disks and snapshots, whose storage is not in the set, are settled as
   removed, and drafts are retired. A `backup.restore` job is queued.
3. Start `diskora-server`. The restore job re-imports each version into a
   fresh volume and checks it against the manifest's digest. It is safe to
   run again: a version already restored under its recorded identity, with
   the right digest, is left alone.
4. Clients keep their enrollment and assignments, and boot onto fresh
   private volumes.

### Evidence

- `apps/server/tests/operations.rs` covers backup and restore, in memory:
  - two versions plus the catalog in the set, digests equal to the recorded
    ones,
  - a refusal onto a server that already has a catalog,
  - a tampered file refused with no catalog written,
  - the restore, with the job restoring both versions, and the client
    booting again onto the published version, and
  - a second run that changes nothing.
- In the storage rehearsal (`tests/storage/rehearse.sh`, real LVM thin and
  LIO, VMs), the `backup` scenario:
  - writes the set, then removes every Diskora volume, every export and the
    catalog,
  - checks that a tampered copy is refused,
  - restores offline, then checks that the restore job's bases are equal to
    their sources byte for byte, and
  - boots the UEFI client to `DISKORA_SAN_READY` from the restored image.

This is the same runner with a fresh pool, standing in for a replacement
server. A restore onto separate physical hardware is part of the v0.8.0
gate that remains open.

## QoS and degraded links

Per-client bandwidth or IOPS limits are **not implemented**. LIO has no
per-initiator rate control. Shaping per client IP with `tc` on the storage
interface is possible, but has not been built or measured. BootStorm
admission is the only fairness mechanism Diskora has.

What is measured, in VMs only: the storage rehearsal's `degraded` scenario
boots the UEFI client with netem on the server's interface. It runs once
with 20 ms delay and 1% loss, then again with 50 ms and 2%, and records the
time to `DISKORA_SAN_READY` against the clean baseline. Results are in each
run's `results.jsonl`, with the archived numbers in
[BENCHMARKS.md](../BENCHMARKS.md#degraded-links-vm). Capacity results
beyond three simultaneous VM clients (the BootStorm scenario) need lab
hardware.
