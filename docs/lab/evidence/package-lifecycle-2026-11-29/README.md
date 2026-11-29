# Package lifecycle evidence: 2026-11-29

`tests/package/lifecycle.sh` produced these files in CI run 46239902948
(commit `88ed368`), as root on a disposable GitHub-hosted Ubuntu 24.04.5
runner (kernel 7.0.0-1020-azure, systemd 255, dpkg 1.22.6). The real
packages ran under the runner's own systemd. All 10 steps passed
(`results.jsonl`).

| Package | Built from |
| --- | --- |
| `diskora_0.1.0~ci0.v07` | Commit `8409625`, the last v0.7.0 commit (catalog schema 4), with its own units, configs and docs. It stands in for the previous release. |
| `diskora_0.1.0~ci1.88ed368`, `diskora-agent_…` | This commit (schema 5), with the dashboard |

Package digests are in `environment.txt`. CI built the new packages twice
and got the same bytes.

| Step | Result |
| --- | --- |
| Fresh install | Account created (`account.txt`). The server is enabled and running, and the helper and dnsmasq are not. The admin listener is on loopback, boot is `disabled`, and no DHCP/TFTP port is open. `/etc/diskora` is 0750 `root:diskora`, and the token is 0600 `diskora`. `helper.toml` allows the real UID (`permissions-install.txt`). |
| Upgrade | The catalog was copied as `pre-migration-4` before migration 5 ran (`journal-server.txt`). The operator created before the upgrade is there, and `/etc/diskora` is byte-identical (`config-sums-install.txt`). |
| Downgrade without rollback | The older server did not start, the package said so (`apt-downgrade-refused.txt`), and the catalog's SHA-256 was unchanged. Re-upgrading recovered everything. |
| Rollback | `catalog rollback` refused without `--yes`, then set the upgraded catalog aside and installed the copy (`rollback.json`). The older package ran on it. Data from before the upgrade was there, and changes made after it were not, as documented. |
| Upgrade again | The changes made after the rollback were kept. A fresh copy became `pre-migration-4`, and the earlier one became `.1` (`catalog-status-upgrade-again.json`). |
| Remove, reinstall | Remove stopped the server and removed the binaries and units. It kept `/etc/diskora` and the catalog, and reinstalling picked both up. |
| Purge | Deleted the generated configuration, the unit files and the enablement links. It kept `/var/lib/diskora` and said so (`apt-purge.txt`, `after-purge.txt`). |
| Agent package | Enabled, but not started without `/etc/diskora/agent.toml` (`agent-condition.txt`). Purged cleanly. |

**This is a VM result.** The same procedure on a physical server is part
of the open v0.9.0 gate.
