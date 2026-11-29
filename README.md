# Diskora

Free, open-source diskless boot and network storage for gaming cafés, schools,
labs, and other managed fleets. Local-first: no account, subscription, cloud
dependency, or client cap.

> **Status: pre-release (working toward 0.1.0).** This release covers the Rust
> service, CLI, enrollment, and boot policy for one Linux diagnostic profile.
> The PXE → iPXE → HTTP boot chain is verified in VMs (UEFI and Legacy, with
> ProxyDHCP and dedicated DHCP) but not yet on physical hardware.
>
> These are implemented:
>
> - system-disk storage: images, private client volumes, writeback modes,
>   snapshots, durable jobs, and the restricted storage helper
> - BootStorm boot admission
> - an optional writethrough NVMe read cache
> - GameDisk and GameSync: shared game bases served as extra LUNs with
>   private writes per client, staged incremental updates, scheduled
>   promotion, and rollback
> - management: a web dashboard and Tauri desktop app, scoped operator
>   roles, optional Windows/Linux agents with authorized reboot, shutdown and
>   Wake-on-LAN, and Diskora Doctor ([docs/management.md](docs/management.md))
> - hardening: TLS listeners, credential rotation, request limits, a
>   Secure Boot path, unit sandboxing and supply-chain checks
>   ([docs/security.md](docs/security.md))
> - operations: several boot segments and VLANs, health alerts, and backup
>   sets with offline restore ([docs/operations.md](docs/operations.md))
> - Debian packages with install, upgrade-safe catalog migration, rollback
>   and uninstall ([docs/upgrade.md](docs/upgrade.md)). Fault, timing and
>   soak harnesses ([docs/qualification.md](docs/qualification.md)), and a
>   pilot guide ([docs/pilot.md](docs/pilot.md))
> - the release path: a frozen admin API ([docs/api/v1.md](docs/api/v1.md)),
>   a compatibility policy ([docs/compatibility.md](docs/compatibility.md)),
>   and signed, checksummed releases with SBOMs and third-party notices
>   ([docs/release.md](docs/release.md))
>
> They are tested against an in-memory backend, and in CI against a real LVM
> thin pool and LIO with QEMU clients (`tests/storage/rehearse.sh`). No
> physical client has booted an operating system from them yet. No game title,
> launcher or anti-cheat has been tested, and no performance result is
> claimed ([BENCHMARKS.md](BENCHMARKS.md)). See
> [the implementation plan](Diskora_IMPLEMENTATION_PLAN.md) for the roadmap and
> [CHANGELOG.md](CHANGELOG.md) for what each gate has actually proven.

## How it fits together

```
firmware PXE ──ProxyDHCP/TFTP (dnsmasq)──▶ iPXE ──HTTP──▶ diskora-server boot listener
                                            │              │  GET /boot/v1/clients/{mac}.ipxe
operator ──diskora CLI──▶ admin API (127.0.0.1 only) ──────┤
                                            │              ▼
                                            │        SQLite catalog ── jobs, audit
                                            │              │ Unix socket, peer UID checked
                                            │              ▼
                                            │        diskora-helper (root): LVM thin pool + LIO
                                            └──iSCSI sanboot──▶ client's private thin volume
```

- **diskora-server** runs two listeners:
  - **admin** (loopback only): `GET /healthz`, plus the bearer-token API under `/api/v1`.
  - **boot** (on `boot.boot_address`, only when boot is enabled): iPXE scripts and checksum-pinned diagnostic artifacts. It has no admin routes.
- A client is **discovered** the first time it requests a script. It gets a script that exits back to firmware until an operator **enrolls** it and **assigns** it `linux-diagnostic` or `system-disk`.
- **diskora-helper** is the only process that runs as root. It accepts a closed set of typed requests, from allowed UIDs only, and acts only on `dsk-*` volumes in one approved thin pool and `dsk-*` exports on one approved portal. See [docs/lab/storage.md](docs/lab/storage.md).
- Boot is **disabled by default**. Proxy mode needs an explicit interface and subnet. Dedicated DHCP also needs `allow_dedicated_dhcp = true` and a lease range.

`diskora boot dnsmasq-config` renders the dnsmasq configuration for the boot
segment as a read-only preview. See [docs/lab/network-boot.md](docs/lab/network-boot.md)
for install, packet-capture diagnostics, and uninstall. `tests/boot/run.sh` boots
OVMF and SeaBIOS VMs through the whole chain in an isolated namespace lab, and
CI runs it on every push.

The remaining v0.1.0 gate is physical. [docs/lab/physical-boot.md](docs/lab/physical-boot.md)
covers the Linux cold-boot runs and the Windows 11 iSCSI feasibility experiment.
`tests/physical/record.sh` records and checks each physical boot.
`tests/iscsi/lio_lab.py` creates disposable LIO targets, and
`tests/iscsi/rehearse.sh` rehearses their iSCSI sanboot in VMs on every push.

## Build and test

Requires the Rust toolchain pinned in `rust-toolchain.toml`. SQLite is bundled.

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --locked
```

## Install

On Ubuntu 24.04 LTS, install the package built by `packaging/deb/build.sh`
(or from a release):

```sh
sudo apt install ./diskora_<version>_amd64.deb
diskora status
```

It starts only the server, on loopback, with boot disabled. Upgrades copy
the catalog before migrating it. [docs/upgrade.md](docs/upgrade.md) covers
install, upgrade, rollback and uninstall.

## Try it locally

```sh
mkdir -p /etc/diskora /var/lib/diskora
cp config/diskora.example.toml /etc/diskora/diskora.toml
head -c 32 /dev/urandom | base64 | install -m 0600 /dev/stdin /etc/diskora/admin.token

diskora config check --config /etc/diskora/diskora.toml
diskora-server --config /etc/diskora/diskora.toml &

diskora status
diskora clients list
diskora clients enroll <client-id>
diskora clients assign <client-id> linux-diagnostic
```

Both binaries read `--config`, or `DISKORA_CONFIG`, and default to
`/etc/diskora/diskora.toml`. The CLI reads the admin token from
`admin.token_file`. It is never accepted as an argument. Add `--json` for
machine-readable output. Set the server log level with `DISKORA_LOG`, for
example `DISKORA_LOG=debug`.

To enable boot, build the diagnostic payload on a Linux host, then paste the
profile block it prints into the config:

```sh
KERNEL=/boot/vmlinuz-$(uname -r) boot/diagnostic/build.sh out/diagnostic
```

The payload's `/init` prints `DISKORA_DIAG_READY` to every active console.

To boot system disks, set up the helper and a thin pool
([docs/lab/storage.md](docs/lab/storage.md)), uncomment `[storage]`, then:

```sh
diskora images create win11
diskora images import win11 /var/lib/diskora/import/win11.raw
diskora images publish win11 1
diskora clients assign <client-id> system-disk --image win11 --writeback persistent
diskora clients reset <client-id>          # verified detach, then discard its writes

# GameDisk: a game library as LUN 1 of the client's export, private writes per client
diskora images create steam --kind game
diskora images import steam /var/lib/diskora/import/steam.img
diskora images publish steam 1
diskora games assign <client-id> steam --lun 1 --writeback disposable
diskora images update steam /var/lib/diskora/import/steam-patched.img   # stages v2: changed blocks only
diskora images publish steam 2 --at 2026-12-01T05:00:00+08:00           # scheduled promotion
diskora images rollback steam
```

See [docs/lab/gamedisk.md](docs/lab/gamedisk.md).

## Management

The dashboard is served at `/ui/` on the admin listener when
`admin.ui_dir` is set, and the same build runs in the Tauri desktop app
(`desktop/`). Operators sign in with a scoped token (`viewer`, `operator` or
`admin`). Agents on client OSes report telemetry and carry out
operator-requested reboot and shutdown. `diskora doctor` and the Doctor page
run read-only checks with remedies. See [docs/management.md](docs/management.md).

```sh
diskora operators create alice --role operator --token-out alice.token
diskora clients agent-credential <client-id> --out pc-01.token
diskora clients action <client-id> reboot
diskora doctor --bundle support.json
```

## Admin API (v0.1.0)

The complete reference, with every route and its role, is
[docs/api/v1.md](docs/api/v1.md). The tables below show how the API grew.

| Method and path | Auth | Result |
| --- | --- | --- |
| `GET /healthz` | none | `{"status":"ok"}` |
| `GET /api/v1/health` | bearer | `200` ready, or `503` when the catalog or required boot config fails |
| `GET /api/v1/clients` | bearer | `{"clients":[{"id","mac","state","profile"}]}` |
| `POST /api/v1/clients/{id}/enroll` | bearer | Idempotent. Preserves an existing assignment |
| `PUT /api/v1/clients/{id}/assignment` | bearer | Body `{"profile":"linux-diagnostic"}`. Returns `409 client_not_enrolled` before enrollment |

Errors look like `{"error":{"code":"…","message":"…"}}`. Codes are stable.

### Storage routes (with `[storage]`)

All need the bearer token and answer `503 storage_disabled` without
`[storage]`. Routes marked *job* record a durable job and answer `202` with
it; follow it with `GET /api/v1/jobs/{id}?wait=<seconds>`. A job request may
carry `Idempotency-Key`: a repeat returns the original job, a different
request with the same key gets `409 idempotency_conflict`. Responses echo
`X-Correlation-Id`.

| Method and path | Result |
| --- | --- |
| `PUT /api/v1/clients/{id}/assignment` | Also accepts `{"profile":"system-disk","image":"<name>","writeback":"disposable\|persistent\|maintenance"}`, optional `"version": <n>` |
| `GET /api/v1/storage` | Thin pool usage, thresholds, whether new allocations are admitted |
| `GET /api/v1/storage/metrics` | BootStorm admission (booting, waiting, totals, wait percentiles), boot preparation latency, pool and cache |
| `GET /api/v1/storage/cache`, `POST …/cache/attach`, `POST …/cache/detach` | Writethrough read cache status; *job* attach and detach |
| `GET /api/v1/images`, `POST /api/v1/images`, `GET /api/v1/images/{image}` | List, create (`{"name","kind":"system\|game"}`), show with versions and publication history |
| `POST /api/v1/images/import` | *job* `{"image","path","format":"raw\|vhd\|vhdx\|wim"}` (+ `wim_index`, `size_bytes` for WIM; no WIM for games) |
| `POST /api/v1/images/{image}/publish` | *job* `{"version": <n>}`, optional `"at"` to schedule it |
| `POST /api/v1/images/{image}/update` | *job* `{"path"}`, optional `"from_version"`: a new version from a same-size RAW file, changed blocks only |
| `POST /api/v1/images/{image}/rollback` | *job*, optional `{"version": <n>}`: back to the version that was live before |
| `GET /api/v1/clients/{id}/games`, `PUT`/`DELETE …/games/{game}` | Game assignments (`{"lun":1-7,"writeback","version"}`) and live game disks |
| `POST /api/v1/clients/{id}/games/{game}/reset`, `…/promote` | *job*: discard one game disk; turn a detached maintenance game disk into a new version |
| `POST /api/v1/game-disks/{id}/recover` | Recover an `unknown` game disk (`{"action":"adopt\|forget"}`) |
| `POST /api/v1/images/{image}/versions/{n}/retire` | *job*; `409 version_in_use` while referenced |
| `POST /api/v1/images/{image}/versions/{n}/export` | *job* `{"path"}` |
| `GET /api/v1/clients/{id}/session`, `GET /api/v1/sessions` | Live sessions (never the CHAP secret) |
| `POST /api/v1/clients/{id}/reset` | *job*: verified detach, then remove the private volume |
| `GET`/`POST /api/v1/clients/{id}/snapshots`, `DELETE …/snapshots/{sid}` | List; *job* create (`{"label","keep"}`); *job* delete |
| `POST /api/v1/clients/{id}/restore` | *job* `{"snapshot"}` |
| `POST /api/v1/clients/{id}/promote` | *job*: a detached maintenance session becomes a new validated version |
| `GET /api/v1/jobs`, `GET /api/v1/jobs/{id}`, `POST /api/v1/jobs/{id}/cancel` | Jobs |
| `GET /api/v1/events` | Server-sent events for job, image, version, session and snapshot changes |
| `POST /api/v1/storage/reconcile`, `GET /api/v1/storage/orphans`, `POST /api/v1/sessions/{id}/recover` | Reconciliation and recovery (`{"action":"adopt\|forget"}`) |
| `GET /api/v1/audit` | Audit log, newest first (`?correlation_id=`) |

### Management routes (v0.6.0)

Every admin route has a required role (`viewer`, `operator` or `admin`; see
[docs/management.md](docs/management.md#roles)). The bootstrap token is
`admin`.

| Method and path | Role | Result |
| --- | --- | --- |
| `GET /api/v1/whoami` | viewer | The caller's name and role |
| `GET /api/v1/events` | viewer | Server-sent events; `Last-Event-ID` replays missed events or sends `resync` |
| `GET /api/v1/doctor`, `GET /api/v1/doctor/bundle` | viewer, operator | Doctor checks; a support bundle without secrets |
| `GET`/`POST /api/v1/operators`, `POST …/{id}/rotate`, `POST …/{id}/revoke` | admin | Operator accounts; tokens are shown once |
| `GET /api/v1/fleet` | viewer | Every client's agent credential and observed runtime |
| `POST`/`DELETE /api/v1/clients/{id}/agent-credential` | admin | Issue (token shown once) or revoke |
| `GET`/`POST /api/v1/clients/{id}/actions`, `POST /api/v1/actions/{id}/cancel` | viewer, operator | Fleet actions `{"kind":"reboot\|shutdown\|wake"}` |

Agent listener (`[agents]`, agent token): `POST /agent/v1/heartbeat` and
`POST /agent/v1/actions/{id}/result`.

Boot listener: `GET /boot/v1/entry.ipxe` (chains by `${netX/mac}`),
`GET /boot/v1/clients/{mac}.ipxe` (a `sanboot` script with the session's
initiator name and CHAP credentials for `system-disk`), and
`GET /boot/v1/artifacts/linux-diagnostic/{kernel,initrd}`. A malformed MAC
returns `400` without a catalog write. Every response sets
`Cache-Control: no-store`. Each request is logged as `boot request` with the
peer address, path, status, and bytes sent.

## Layout

| Path | Contents |
| --- | --- |
| `apps/server` | `diskora-server` binary and library (config, catalog, API, boot policy, storage jobs) |
| `apps/cli` | `diskora` operator CLI |
| `apps/helper` | `diskora-helper`: the restricted root helper (LVM thin volumes, LIO targets, import/export) |
| `apps/agent` | `diskora-agent`: the optional client agent (Windows and Linux) |
| `web/` | The React/TypeScript dashboard, its unit tests and Playwright end-to-end tests |
| `desktop/` | The Tauri desktop app around the dashboard |
| `crates/storage` | Helper protocol, validated names, socket client, and the in-memory test backend |
| `migrations/` | SQLite schema; `CHECKSUMS` locks released migrations |
| `boot/diagnostic/` | Diagnostic initramfs `/init` and reproducible build script |
| `boot/systemd/` | `diskora-server`, `diskora-helper`, `diskora-dnsmasq` and `diskora-agent` units |
| `tests/boot/` | Namespace/QEMU boot harness and packet-capture analyzer |
| `tests/iscsi/` | Disposable LIO lab targets, scratch LUN builder, and the iSCSI sanboot rehearsal |
| `tests/physical/` | Evidence recorder for physical boot runs |
| `tests/storage/` | System-disk rehearsal: server and helper on a real LVM thin pool and LIO, with QEMU clients; fault scenarios and soak mode |
| `tests/package/` | Package lifecycle test: install, upgrade, rollback, uninstall under systemd |
| `tests/soak/` | Soak summarizer and its tests |
| `packaging/` | Debian package build, release assembly, third-party notices |
| `benchmarks/` | fio workload, run driver and summarizer; method and results in `BENCHMARKS.md` |
| `docs/` | Management, security, operations, upgrade, qualification, pilot, release and compatibility guides; the API reference (`docs/api/`) |
| `docs/lab/` | Network-boot, storage, GameDisk and physical-boot lab guides, record templates, and archived evidence |
| `config/` | Example server and helper configuration |

## License

Apache-2.0. See [LICENSE](LICENSE). Operators supply appropriately licensed
Windows, WinPE, and game media.
