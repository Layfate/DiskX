# Recovery guide

What to do when something is wrong. Start with `diskora doctor`: each
failing check names its own remedy, and these entries go into more detail.
Before changing anything in a bad situation, take a support bundle
(`diskora doctor --bundle incident-<date>.json`, with no secrets) and a
copy of `/var/lib/diskora/catalog.db*`.

The first move for any outage that affects clients: `sudo systemctl stop
diskora-dnsmasq`. Clients then fall back to their next boot device, and
nothing else is touched.

## The server does not start

`journalctl -u diskora-server -b` says why. `systemctl start` waits for
the server to become ready, so a failure shows there.

| Message | Cause and fix |
| --- | --- |
| A configuration error (unknown key, bad subnet, …) | `diskora config check` shows the same message, with the key. Fix the file. |
| `token file … is accessible by group or others` | `chmod 600 /etc/diskora/admin.token` (owned by `diskora`) |
| `the catalog was upgraded by a newer Diskora` | An older package is installed over a newer catalog. Reinstall the newer package, or [roll back](upgrade.md#rollback) properly. |
| `catalog migration failed` | Restore the pre-migration copy with `diskora-server catalog rollback --yes`, then report the failure with the journal |
| An address is already in use | Another service holds the admin, agent or boot port (`ss -ltnp`) |
| A diagnostic payload checksum mismatch | The kernel or initrd changed after its SHA-256 was configured. Rebuild with `boot/diagnostic/build.sh`, and paste the new block. Readiness is `503` until then. |

## The catalog is damaged

When `catalog.integrity` fails, or SQLite reports corruption:

1. Stop the server, and copy `catalog.db`, `catalog.db-wal` and
   `catalog.db-shm` somewhere safe.
2. Pick what to go back to:
   - the newest backup set, through [restore](operations.md#restore-onto-a-replacement-server).
     On the same server, move the damaged catalog away first, because
     restore needs an empty `catalog.path`.
   - a `catalog.db.pre-migration-*` copy, if the damage followed an
     upgrade (`diskora-server catalog status` lists them).
3. Start the server. Reconciliation settles the restored catalog against
   what the helper sees: `diskora storage sessions`, `diskora storage
   orphans`.

## Storage

| Symptom | Fix |
| --- | --- |
| `storage.helper` fails, and system-disk clients get `503` | `systemctl status diskora-helper` and its journal. Usual causes: `helper.toml` (validate it with `diskora-helper --config /etc/diskora/helper.toml --check`), the volume group or thin pool missing or inactive (`vgchange -ay`), LIO modules or configfs |
| Pool data or metadata near its limit, and new sessions refused | Free space: reset disposable or unneeded clients, delete old snapshots, retire unused versions. Or grow the pool (`lvextend` on the pool or its metadata). Admission resumes by itself below the limit. |
| The pool is in out-of-data-space mode | Writes fail until space is freed. Free space as above, and the pool returns to write mode. Check with `lvs -o+lv_health_status`. |
| A session is `unknown`, and its client gets `503` | `diskora storage recover <session> adopt` keeps the volume that now has the session's name. `forget` marks the session removed without touching storage. |
| Orphan volumes | `diskora storage orphans`. Diskora never removes them. Inspect with `lvs -o+lv_uuid,lv_tags`, then `lvremove` the ones you do not need. |
| A client is always told to retry | Its previous session is still logged in. Wait for the target's timeout (under a minute), or check `diskora clients session <id>` for the initiator that is still logged in. |
| Reset fails with `session_attached` | The client is still logged in. Shut it down, then reset again. |
| The read cache shows dirty blocks | It should be writethrough with none. Detach it (`diskora storage cache detach`), which flushes and keeps the volume, then check the pool with `lvs`. |

After a server power loss, the pool's metadata is checked by LVM when it
activates. If activation fails with a `thin_check` error, do not run
`thin_repair` on the only copy. Copy the metadata first, and see
`lvmthin(7)`.

## Credentials

| Situation | Fix |
| --- | --- |
| Bootstrap token lost or leaked | `sudo diskora token rotate-bootstrap` writes a new one. The server picks it up within seconds, and the old one stops working. |
| An operator token leaked | `diskora operators revoke <id>`, or `rotate` to issue a replacement |
| An agent credential leaked, or the client was re-imaged | `diskora clients revoke-agent <id>`, then issue a new one |
| A TLS certificate expired or was replaced | Put the new files at the configured paths. They are re-read when they change, without a restart. |
| Locked out after failed attempts | The lockout ends by itself. Find out who was trying: `journalctl -u diskora-server` logs each refusal with the address. |

## The whole server is lost

[Restore the newest backup set onto a replacement server](operations.md#restore-onto-a-replacement-server).
Clients keep their enrollment and assignments, and start from their
assigned image on fresh private volumes. Persistent writes made after the
backup, snapshots and game disks are not in the set.

## Rolling back an upgrade

See [upgrade.md](upgrade.md#rollback): roll the catalog back with the newer
package still installed, then install the older package.
