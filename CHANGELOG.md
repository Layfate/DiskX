# Changelog

All notable changes to DiskX. Versions follow [Semantic Versioning](https://semver.org/).
Each release records the evidence behind its gate. Untested paths are not claimed.

## [Unreleased]

## [0.1.0-alpha.1] - 2026-11-29

First public pre-release, for lab testing only. Everything below is
implemented and passes CI in VMs and on a real LVM thin pool and LIO, but
no physical client has booted from DiskX yet, so no milestone gate has
passed (see the gate notes at the end) and nothing here is supported for
production use. Verify downloads as described in
[docs/release.md](docs/release.md).

### Added

- **Renamed from Diskora to DiskX.** Binaries, crates, Debian packages,
  systemd units, the service user, `/etc/diskx` and `/var/lib/diskx` paths,
  `DISKX_*` environment variables and boot markers, and the desktop
  identifier (`org.diskx.desktop`) all use the new name, with a new logo and
  app icons. Nothing had been released under the old name, so there is no
  migration path. The archived logs in `docs/lab/evidence/` were captured
  before the rename and keep the old `diskora`/`DISKORA_*` names.
- **Task 1: service and validated configuration.** Typed TOML config, with boot
  disabled by default. Validation rejects: a blank or invalid interface; an
  out-of-subnet or reserved boot address; dedicated DHCP without
  `allow_dedicated_dhcp = true`; an out-of-subnet, reversed, or overlapping
  lease range; a lease range outside dedicated mode; a non-loopback admin
  listener; and unknown keys. `diskx config check` validates without
  starting anything. `diskx-server` validates before binding and shuts down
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
  busybox initramfs that prints `DISKX_DIAG_READY`.

- **Task 4: isolated UEFI and Legacy PXE.**
  - `diskx boot dnsmasq-config` renders a read-only preview of a
    self-contained dnsmasq config. It covers ProxyDHCP via `pxe-service`, or
    dedicated DHCP via `dhcp-boot`. iPXE is tagged by option 175 or user class
    `iPXE`, and every bootstrap rule is `tag:!ipxe`. It binds to one
    interface, disables DNS, and uses `leasefile-ro` in proxy mode.
  - New `[boot]` keys: `tftp_root`, `lease_file`, and
    `bootstrap.{bios,efi_x86_64}`.
  - `GET /boot/v1/entry.ipxe` chains by `${netX/mac}`.
  - systemd units for `diskx-server` and a separate `diskx-dnsmasq`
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

- **Toward 0.2.0 and 0.3.0: system-disk storage.** Implemented and tested
  against an in-memory backend only. Nothing here is LVM, LIO, VM or physical
  evidence. See [docs/lab/storage.md](docs/lab/storage.md).
  - `diskx-helper`, the only process that runs as root. It takes one typed
    JSON request per connection on a Unix socket, from root or UIDs in its own
    `helper.toml` allowlist. It acts only on `dsk-*` thin volumes in one
    approved pool and `dsk-*` LIO targets on one approved portal. Mutations
    carry the LVM UUID the catalog recorded and are refused on a mismatch.
    Imports read only inside `import_dirs`, and exports only create new files
    directly inside `export_dirs`. Data operations claim their volume, so
    metadata changes on it answer `busy`. Verified detach blocks new logins,
    confirms no session remains, and only then removes the export.
  - `crates/storage`: the protocol, validated names (owned names, IQNs, CHAP
    credentials with a redacting `Debug`), the socket client, and an
    in-memory backend that enforces the helper's rules on real bytes.
  - Catalog (`migrations/0002_storage.sql`): images with a published-version
    pointer guarded by triggers; versions `draft → validated → published →
    retired` with source format, OS build, driver profile, size, layout,
    BLAKE3 and parent; storage sessions; snapshots; durable jobs; and an audit
    log. Clients gain the `system-disk` profile with an image, an optional
    version pin and a writeback mode.
  - Durable jobs: import (RAW, VHD, VHDX, and WIM onto a new GPT disk),
    publish, retire, export, reset, snapshot, snapshot delete, restore, and
    maintenance promotion. One running job per image or client. Idempotency
    keys, cancellation, progress, correlation IDs, and SSE events.
  - Boot: an enrolled `system-disk` client gets a `sanboot` script for its
    private thin snapshot, with a per-client initiator name and a per-session
    CHAP secret. A client whose previous session is still logged in is told
    to retry, and one that storage cannot serve gets `503`.
  - Writeback: `disposable` (a new volume each boot), `persistent` (kept until
    reset) and `maintenance` (an exclusive clone, promoted to a new version).
    Live sessions stay pinned to their version when another is published.
  - Admission control: new sessions, imports, snapshots and promotions stop
    at `max_data_percent` or `max_metadata_percent` of the thin pool.
  - Reconciliation at startup and on demand. Interrupted jobs fail. Sessions,
    snapshots and drafts are settled against what the helper lists. Anything
    not provably DiskX's is left in place as `unknown`, for operator
    `adopt` or `forget`.
  - CLI: `images`, `storage`, `jobs`, `audit`, and `clients
    assign … system-disk|session|reset|snapshot|snapshots|delete-snapshot|restore|promote`.
  - `boot/systemd/diskx-helper.service`, `config/helper.example.toml`, and
    a `[storage]` block in `config/diskx.example.toml`.
  - Boot may be enabled with `[storage]` alone; a `linux-diagnostic` profile
    is no longer required then. Reconciliation also finishes removing the
    volumes of retired versions whose cleanup could not reach the helper.
  - `tests/storage/rehearse.sh`: `diskx-server` (unprivileged) and
    `diskx-helper` (root) on a loop-device LVM thin pool and LIO, with
    QEMU clients booting through the server's own sanboot scripts. It runs in
    CI.

- **Toward 0.4.0: BootStorm and SmartCache.** Mechanism only; see
  [BENCHMARKS.md](BENCHMARKS.md) for what has not been measured.
  - BootStorm: at most `storage.bootstorm.max_booting` clients are inside
    their boot window at once. Others get a retry script with per-MAC
    jitter and are served first come, first served. A client keeps its place
    across retries and loses it after three silent retry periods. A boot
    that ends without a sanboot frees its slot. `max_provisioning` bounds
    concurrent storage preparation.
  - SmartCache: an operator-created LV named by `cache_volume` in
    `helper.toml` can be attached in front of the thin pool's data as an LVM
    dm-cache, in writethrough mode only, and detached again. Its status
    shows mode, block use, dirty blocks and hit and miss counters.
  - `GET /api/v1/storage/metrics`: admission state and totals, wait and
    boot-preparation percentiles, pool and cache. `GET /api/v1/storage/cache`
    and `cache.attach` / `cache.detach` jobs. CLI: `storage metrics` and
    `storage cache status|attach|detach`.
  - `benchmarks/`: a read-only fio workload, a driver that keeps every raw
    run, and a summarizer that compares medians and reports whether every
    run improved. `BENCHMARKS.md` records the method.

- **Toward 0.5.0: GameDisk and GameSync.** See
  [docs/lab/gamedisk.md](docs/lab/gamedisk.md). No Windows client, launcher or
  anti-cheat has been tested.
  - Game images (`images create --kind game`, `migrations/0003_games.sql`):
    versioned read-only game bases. They cannot be a system-disk assignment,
    and WIM imports are refused for them.
  - Game assignments: an enrolled client gets games at LUNs 1 to 7, as
    `disposable`, `persistent` or `maintenance`, with an optional version
    pin. On each system-disk boot, every assigned game gets a game disk: a
    private thin snapshot of the game version, exported as that LUN of the
    client's own target, next to the system disk at LUN 0.
  - Running clients keep their versions. The helper refuses to remove or
    remap a LUN while an initiator is logged in, and changes nothing. A
    disposable game disk is replaced only at a boot after the session is
    gone, and the client is told to retry meanwhile. Persistent and
    maintenance game disks keep their version until a reset. A game that
    cannot be served is skipped with a note in the boot script, and the
    system disk still boots.
  - Helper: `target_ensure` takes extra LUNs. Each LUN has its own
    backstore, ownership is checked by UUID, and a volume is exported once at
    any LUN. Teardown removes every LUN's backstore. The new `volume_sync`
    makes a writable snapshot of the parent equal to a same-size RAW source,
    writing only the 64 KiB blocks that differ, then flushes and verifies by
    reading back.
  - GameSync:
    - `images update` stages an incremental version.
    - `games promote` turns a detached maintenance game disk, the authorized
      updater's output, into a new validated version.
    - `images publish --at` schedules a promotion as a durable job with
      `not_before`. It is cancellable, survives restarts, and checks the
      digest when it runs.
    - `images rollback` returns to the version that was live before, from a
      publication history (`image_publications`) that every pointer move now
      records.
  - Client reset also discards game disks. Reconciliation, orphans,
    `version_in_use` and retire cover game disks and game pins. Unknown game
    disks are recovered with `games recover adopt|forget`.
  - API: `POST /images/{image}/update`, `POST /images/{image}/rollback`,
    `"at"` on publish, `"kind"` on image create, `publications` on image
    views, `GET|PUT|DELETE /clients/{id}/games[/{game}]`,
    `POST /clients/{id}/games/{game}/reset|promote`, and
    `POST /game-disks/{id}/recover`. CLI: `games list|assign|unassign|reset|promote|recover`.
  - Local-OS hybrid mode for incompatible titles was evaluated, not built.
    The evaluation is in the guide. It needs a game-only export and a
    credential path, proposed with the v0.6.0 Windows agent.
  - `docs/lab/templates/game-compat.md` is the per-title launcher and
    anti-cheat record.

- **Toward 0.6.0: management.** See [docs/management.md](docs/management.md).
  Tested against the in-memory backend and in a browser against the
  `devserver` example. No agent has run on a physical client yet.
  - Operator roles (`migrations/0004_operators_fleet.sql`):
    - `viewer`, `operator` and `admin` tokens, stored as SHA-256 digests and
      shown once. They support expiry, rotation and final revocation. The
      bootstrap token is `admin`.
    - Every admin route has an explicit role in one policy table. A route
      without a policy is refused for everyone.
    - Refusals are audited. Jobs and audit entries now name the operator
      instead of `admin-token`.
    - Enrollment, assignment and first discovery are audited.
  - Events (`GET /api/v1/events`):
    - The stream moved out of storage. Clients, actions and agents now
      publish events too.
    - IDs are `<epoch>-<seq>`, and the last 1024 events are kept.
      `Last-Event-ID` replays what a client missed, or sends `resync`.
      Every stream opens with `hello` and its epoch.
  - Web dashboard (`web/`, React + TypeScript + Vite):
    - Served at `/ui/` when `admin.ui_dir` is set, with a strict CSP.
    - Pages: overview, clients (enroll, assign, session, snapshots, reset,
      fleet actions, agent credentials), images, jobs, Doctor, audit and
      operators.
    - Controls depend on the role.
    - Destructive actions get a confirmation listing what they affect.
    - It reconnects and reloads after a dropped stream or a server restart.
  - Desktop app (`desktop/`, Tauri 2): the same build, with no Tauri
    permissions. `admin.allowed_origins` enables CORS for it.
  - Agents (`apps/agent`, `[agents]`):
    - One credential per enrolled client, and a separate listener.
    - Heartbeats carry hostname, OS, uptime and system-disk type.
    - Operator-requested `reboot` and `shutdown` go through the agent.
      Server-sent Wake-on-LAN covers `wake`.
    - Actions expire when uncollected, and can be cancelled while queued.
    - The listener has no TLS yet, so `allow_plaintext = true` is required.
    - A systemd unit and Windows Task Scheduler steps are included.
  - DiskX Doctor (`GET /api/v1/doctor`, `diskx doctor [--bundle]`):
    - Catalog integrity, boot, helper, pool thresholds, cache mode and
      dirty blocks, unknown and orphan storage, failed and long-running
      jobs, silent agents, and expiring tokens. Each check comes with a
      remedy.
    - Support bundles contain no secrets.
  - CLI: `operators`, `fleet`, `doctor`, `clients
    agent-credential|revoke-agent|action|actions`, and `--token-file`.
  - `apps/server/examples/devserver.rs`: a loopback server with in-memory
    storage, for dashboard development and browser tests.
  - CI: a dashboard job (frozen pnpm install, lint, typecheck, unit tests,
    build, Playwright with axe-core), a Tauri Linux bundle, and a Windows
    `cargo check` of the agent.

- **Toward 0.7.0: security hardening.** See [docs/security.md](docs/security.md)
  and [docs/support-matrix.md](docs/support-matrix.md).
  - HTTPS for the admin and agent listeners (rustls, `ring`), with
    certificates re-read when they change. The admin API listens beyond
    loopback only with TLS. `diskx tls self-signed` makes a certificate.
  - Credential rotation: the bootstrap token is re-read, and `diskx
    token rotate-bootstrap` replaces it. Operator and agent tokens rotate
    and expire.
  - Request limits: a failed-authentication lockout per address, rate
    limits on the boot and agent listeners, and a cap on clients waiting in
    `discovered`.
  - Secure Boot: GRUB scripts (`/boot/v1/clients/{mac}.grub`) for clients
    that boot the signed shim and GRUB, and `diskx boot grub-config`.
  - Boot connections get aggressive TCP keepalive and `TCP_USER_TIMEOUT`.
    GRUB reuses one 4-tuple and leaves data unacknowledged, and stale
    connections blocked the next boot. The boot listener sends title-case
    headers, because GRUB matches `Content-Length` case-sensitively.
  - Unit sandboxing for the server, helper, dnsmasq and agent, held to
    `systemd-analyze security` exposure ceilings in CI. The storage
    rehearsal runs the helper under its unit's own directives.
  - Supply chain: `cargo deny` (licences, advisories, bans, sources), `pnpm
    audit`, CycloneDX SBOMs, Actions pinned to commit SHAs, Dependabot, and
    `SECURITY.md`. sqlx 0.9 with SQLite 3.54 (RUSTSEC-2026-0459).
- **Toward 0.8.0: operations.** See [docs/operations.md](docs/operations.md).
  - `[[boot.segments]]`: further boot segments on other NICs or VLAN
    interfaces. Each is validated like the primary and against the others,
    and has its own boot listener. dnsmasq renders every segment with its
    own tag.
  - Health alerts: the periodic Doctor run opens, updates and resolves
    alerts (one open per check), with events, acknowledgement (`diskx
    alerts ack`) and an optional webhook (`migrations/0005_alerts_backups.sql`).
  - Backup sets: a job writes a consistent catalog copy, every bootable
    image version (digest-checked) and a manifest. `diskx-server restore
    --from` verifies the set, installs the catalog on an empty server, and
    queues a job that re-imports the bases. Doctor checks the backup's age.
  - Dashboard pages for alerts and backups.
  - QoS: per-client limits are not implemented. Boots over degraded links
    are measured in VMs.
- **Toward 0.9.0: upgrades, packaging, faults, soak.** See
  [docs/upgrade.md](docs/upgrade.md), [docs/qualification.md](docs/qualification.md)
  and [docs/pilot.md](docs/pilot.md).
  - The server copies the catalog to `catalog.db.pre-migration-<schema>`
    before it migrates it. When the catalog changed since an earlier copy
    of the same schema, it keeps that earlier copy too, up to two. It
    refuses a catalog from a newer DiskX.
  - `diskx-server catalog status|rollback` reports the schema, or puts a
    copy back and moves the current catalog aside. `migrations/CHECKSUMS`
    locks released migrations.
  - Debian packages (`packaging/deb/build.sh`): `diskx` and
    `diskx-agent`, reproducible.
    - The packages create a `sysusers` account, a loopback-only
      configuration with boot disabled, a `helper.toml` with the account's
      real UID/GID, and a bootstrap token.
    - Only the server is enabled. An upgrade never touches `/etc/diskx`.
      Purge keeps `/var/lib/diskx`.
  - The server unit is `Type=notify`: `READY=1` once every listener is
    bound, so a server that exits at startup fails the start.
  - Every catalog transaction starts with `BEGIN IMMEDIATE`. A read-first
    transaction could fail with `SQLITE_BUSY` at once when another writer
    committed, and the BootStorm test hit this as `catalog_unavailable`.
  - Storage rehearsal scenarios:
    - power loss: dm-flakey drops every write after a flush point,
    - link loss, and client power loss, and
    - five cold and five warm boots, timed.
  - Soak harness: `SOAK_MINUTES` runs boot cycles only.
    `tests/soak/summarize.py` judges memory, descriptors, pool, volumes and
    exports, and a manual workflow runs it in CI.
  - Pilot guide and report template.
- **Toward 1.0.0: stable interfaces and signed releases.**
  - The admin API's route policy is one table, and
    [docs/api/v1.md](docs/api/v1.md) documents it. `tests/api_surface.rs`
    keeps the doc, the table and the router in step.
    [docs/compatibility.md](docs/compatibility.md) is the API,
    configuration and catalog migration policy.
  - `packaging/release.sh` assembles a release: packages, a binary tarball,
    the source archive, third-party notices (`packaging/notices.py`, failing
    on any component without a licence or licence text), SBOMs, and
    `SHA256SUMS`. CI runs it on every change.
  - `.github/workflows/release.yml`:
    - It needs a signed annotated tag that matches the workspace version.
    - It signs `SHA256SUMS` with Sigstore (keyless), attests SLSA
      provenance, and opens a draft release ([docs/release.md](docs/release.md)).
    - It refuses to sign from a private repository.

### Evidence

- **Faults, boot timing, backup and restore on real LVM and LIO, all
  passing, VMs only**
  ([evidence](docs/lab/evidence/storage-rehearsal-2026-11-29/)): CI run
  46239902948, commit `88ed368`. All 53 steps passed, none skipped.

  | Scenario | Result |
  | --- | --- |
  | Boot timing | UEFI: five cold boots at 16 s, five warm boots at 16 s |
  | Degraded links | 43 s at 20 ms + 1% loss, 105 s at 50 ms + 2% (16 s baseline) |
  | Link loss | A 20 s outage with a write pending: the write completed after it, in the same session |
  | Client power loss | The session ended after 45 s; the flushed write survived; the next boot got the same volume |
  | Server power loss | dm-flakey dropped every write after a flushed marker. `thin_check` passed; the marker survived; the base was unchanged; the client booted onto its data again |
  | Backup and restore | 5 versions, 3.37 GB apparent and 84 MB on disk (sparse exports). A tampered set was refused. The restored bases are byte-equal, and a restored client booted |

- **Package lifecycle, all passing, VM only**
  ([evidence](docs/lab/evidence/package-lifecycle-2026-11-29/)): CI run
  46239902948. The last v0.7.0 commit (schema 4) went through install,
  upgrade, a refused downgrade, rollback, a second upgrade, remove,
  reinstall and purge, as the current packages under systemd. The agent
  package installed and purged cleanly. The packages are reproducible.
- **Upgrade and API surface tests** (Windows 11 dev host and Ubuntu CI):
  `apps/server/tests/upgrade.rs` has 9 tests, `api_surface.rs` 2, and the
  soak summarizer 8 Python tests. The helper's sparse export has a unit
  test.

- **System-disk rehearsal on real LVM and LIO, all passing, VMs only**
  ([evidence](docs/lab/evidence/storage-rehearsal-2026-11-28/)): CI run
  46167517306 on GitHub Ubuntu 24.04 with KVM, using kernel 7.0.0-1020-azure,
  LVM 2.03.16, QEMU 8.2.2 and open-iscsi 2.1.9. `diskx-server` ran
  unprivileged and `diskx-helper` as root, on a loop-device thin pool.
  The clients booted scratch disks, not an operating system.

  | Scenario | Result |
  | --- | --- |
  | Helper peer checks | A UID outside `allowed_uids` got `forbidden`; a foreign volume name got `invalid_request`. |
  | Images | Bases are read-only, tagged, and byte-equal to their sources. |
  | Legacy and UEFI sanboot | Ready in 9 s and 17 s, still logged in after the handoff. |
  | Verified detach | A reset while logged in failed with `session_attached` and kept everything. After the session ended, the reset removed the volume and the export. |
  | Disposable | A new volume each boot; the old one was removed. |
  | Guest write and snapshot | A flushed write through a real initiator is on the private volume and survives the next login. The base is unchanged. Restore brings back the snapshot's data. |
  | Read cache | Attached writethrough on `[pool_tdata]`. 71 hits and 9 misses over one boot, 0 dirty blocks; data on the pool after detach. |
  | BootStorm | Three clients at once with `max_booting = 2`: at most 2 admitted, 4 deferrals, all 3 ready. |
  | SIGKILL helper / server mid-import | The published pointer was kept, the draft retired, and the volume removed by reconciliation. |
  | Data exhaustion (`--errorwhenfull y`) | The writer that ran out got an I/O error. The other client's 2 GiB and the base were unchanged, and new sessions were refused. A reset recovered the pool. |

- **GameDisk and GameSync rehearsal on real LVM and LIO, all passing, VMs
  only** ([evidence](docs/lab/evidence/gamedisk-rehearsal-2026-11-28/)): CI
  run 46171929957, with the same environment as the storage rehearsal. A
  Linux host initiator logged in under each client's identity.
  - LUN 1 of two clients' exports held the game base.
  - A flushed write stayed on the writer's game disk, and the other client
    and the base were unchanged.
  - An incremental update with one changed 1 MiB chunk wrote 1048576 of
    33554432 bytes, as a read-only thin snapshot of the parent.
  - A logged-in client kept version 1 after version 2 was published, and
    was told to retry.
  - The next login got version 2.
  - Rollback and a scheduled publication moved the pointer.
  - Resets removed the game disks and their LIO backstores.

  No Windows client or game was involved. All 30 steps of the run passed.
- **GameDisk and GameSync, in-memory backend** (Windows 11 dev host, Rust
  1.100.0). `apps/server/tests/games.rs` has 8 tests:
  - Two clients' writes on their own game disks, with an unchanged base.
  - A running client keeping its game version across a publication, told
    to retry, and getting the new version after logout.
  - A persistent game disk kept until `games reset`.
  - An incremental update that writes exactly one changed 64 KiB block, and
    refuses a size change or a failed sync without leaving a draft.
  - A scheduled publication that waits until due and can be cancelled, with
    bad times refused.
  - Rollback and its history.
  - Maintenance game-disk promotion refused while logged in.
  - The assignment rules.
  - Reset and reconciliation of game disks.

  The fake's LUN rules, and the helper's block-compare sync, have their own
  unit tests. A mutation check broke eight rules on purpose. The matching
  test failed for seven:
  - disposable replacement
  - LUN removal while logged in
  - scheduled waiting
  - changed-blocks-only sync
  - game-disk version references
  - rollback target
  - client reset of game disks

  The eighth, the fast-path "logged in" check before unmapping a single game,
  is backed by the helper's own refusal, so the behavior held. `cargo clippy -D
  warnings` is clean for both targets.
- **Storage, in-memory backend** (Windows 11 dev host, Rust 1.100.0).
  `apps/server/tests/storage.rs` has 21 tests. They cover a validated base that
  is read-only; a failed import that keeps the published pointer and removes
  its draft; idempotent replay and conflict; data and metadata thresholds;
  persistent writes across reboots with an unchanged base; publication that
  leaves live sessions pinned; disposable discard only after verified detach;
  reset refused while logged in; two clients isolated on data; snapshot
  retention and restore; maintenance promotion; retire refused while
  referenced; a verified RAW export; reconciliation after a lost helper, a
  vanished volume, an interrupted job and an orphan draft; and CHAP secrets
  absent from every API listing and event. They also cover finishing the
  cleanup of a failed import's volume, BootStorm waves that are bounded and
  first come first served, a refused boot freeing its slot, and the read
  cache's attach, counters and detach. The BootStorm scheduler has its own
  unit tests on a paused clock. A CLI end-to-end test drives the storage
  flow through the real `diskx` binary.
  A mutation check broke eight storage rules on purpose: verified detach,
  draft cleanup, disposable replacement, pool thresholds, `unknown` session
  handling, retention, version pinning, and retire references. The matching
  tests failed each time.
  `cargo clippy -D warnings` is clean for both the Windows and the
  `x86_64-unknown-linux-gnu` targets, and the whole suite runs on Ubuntu in
  CI.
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
  | Proxy, UEFI (client-arch 7) | Bounded failure with boot disabled: upstream offered, the client was never cataloged, and DiskX sent nothing. Discovery returned the exit script. Enrolled and assigned through the CLI. 3/3 cold boots reached `DISKX_DIAG_READY` in 20 s each. One `ipxe.efi` bootstrap per boot (tsize probe + download), and none after iPXE started. |
  | Proxy, Legacy (client-arch 0) | Same steps. 3/3 cold boots, 10–11 s each. |
  | Dedicated, UEFI + Legacy | Leases came only from DiskX, inside `lease_range`. Boots took 18 s and 10 s. Segments A and B stayed silent. |
  | Competing segment B | Every lease came from B's own DHCP server. DiskX's interface on B sent no DHCP, TFTP or HTTP. The stranger client was never cataloged. |

- **iSCSI sanboot rehearsal, all passing**
  ([evidence](docs/lab/evidence/iscsi-rehearsal-2026-11-27/)): CI run
  45981272732 on GitHub Ubuntu 24.04 with KVM, using kernel 7.0.0-1020-azure
  LIO, python3-rtslib-fb 2.1.74, and the same QEMU, OVMF, SeaBIOS and iPXE
  as above. These are scratch LUNs in VMs, not a Windows or physical result.

  | Scenario | Result |
  | --- | --- |
  | ACL denial | An initiator not in the ACL was refused ("not authorized to access iSCSI target portal group"). There was no session and no handoff. |
  | CHAP denial | The right IQN with a wrong secret got "Login negotiation failed". There was no session and no handoff. |
  | Legacy sanboot | MBR from the LUN, then an INT 13h read of LBA 1 after the handoff printed `DISKX_SAN_READY` in 13 s. The session was still logged in afterwards. |
  | UEFI sanboot | Firmware PXE → `ipxe.efi` → `sanboot`. GRUB from the LUN's ESP read the marker file in 20 s. The session was still logged in afterwards. |

- **Observed protocol detail:** in proxy mode, both firmware and iPXE get
  their boot file in dnsmasq's UDP 4011 boot-server ACK. That ACK echoes the
  address the upstream server granted, and the analyzer treats it as an echo,
  not an allocation, only under that exact condition.
- **VM limits:** QEMU's Legacy NIC ROM is itself iPXE, so the
  `undionly.kpxe` TFTP bootstrap is not exercised in VMs. VM results are not
  physical results.

- **Management, in-memory backend and browser** (Windows 11 dev host, Rust
  1.100.0, Node 24, Chromium from Playwright 1.65.1):
  - `apps/server/tests/management.rs`, 6 tests, covers:
    - Every route has a policy, checked for each role and without a token.
    - Role boundaries.
    - Audit attribution, refusals, and the job actor.
    - Token rotation, expiry and revocation.
    - Event replay, and `resync` for an unknown epoch.
    - Agents limited to their own client: delivery, completion, expiry,
      cancellation, Wake-on-LAN and revocation.
    - Doctor thresholds and remedies, and a support bundle checked against
      every token the test created.
  - `apps/agent/tests/agent.rs`, 4 tests: the real agent against the real
    agent listener on loopback.
  - Vitest, 8 tests: the SSE parser, reconnection with `Last-Event-ID`, a
    reload after a restart, backoff, role gating, and the confirmation
    dialog.
  - Playwright, 4 tests, all passing:
    - An operator provisions, boots, updates (the running client stays on
      v1), diagnoses and resets a client entirely through the dashboard.
    - A viewer sees no controls, and the server answers 403.
    - Keyboard-only operation.
    - Recovery after a server restart while the stream is cut.
  - axe-core reports no serious or critical WCAG 2.1 A/AA violations on
    seven views.
  - A mutation check broke three rules on purpose. Each time, the matching
    test failed:
    - a route missing from the policy table
    - the role comparison
    - the dashboard's resync handling
  - The Tauri desktop app builds on Windows (release, 4.4 MB), but has not
    been driven against a server.

### 1.0.0 beta, RC and stable gates: not passed

The software side of the release path is in place:

- the API reference and its freeze test,
- the compatibility policy,
- reproducible packages,
- the release assembly with notices, SBOMs and checksums,
- Sigstore signing and provenance in the release workflow, and
- the administrator, upgrade, recovery and pilot guides.

Outstanding:

- **Beta entry:**
  - documented reference hardware and game support (needs physical runs),
  - a physical restore, and
  - pilot sites.
- **RC entry:**
  - representative pilot workloads,
  - the 168-hour soak on lab hardware, and
  - a review of fault artifacts from physical runs.
- **Stable:**
  - a support matrix with **supported** lines (all are VM-tested or
    experimental today),
  - a review of the project name's availability and the distribution
    permissions,
  - a public repository, so that releases can be signed (see
    docs/release.md), and
  - the first signed tag.
- Everything that keeps v0.1.0 to v0.9.0 open.

### v0.9.0 gate: not passed

Outstanding:

- The 168-hour soak, on lab hardware (CI runs are capped at 6 hours).
- Cold and warm boot results on physical reference hardware with a real
  OS image. The VM timings are scratch images.
- Power loss of a physical server during client writes.
- Install, upgrade, rollback and uninstall on a physical server (the VM
  runs pass).
- Release-blocking defects: none open that are known, but the physical
  gates above have not run.

### v0.8.0 gate: not passed

Outstanding:

- Restore onto separate physical hardware, and boot a restored client
  there.
- Capacity results beyond three simultaneous VM clients, and degraded-link
  results on real links.

### v0.7.0 gate: not passed

Outstanding:

- Real firmware trust: Secure Boot with the vendor's own keys, TPM state,
  and a published hardware matrix with **supported** lines.

### v0.6.0 gate: not passed

Outstanding:

- The UI flow on lab hardware: a physical client provisioned, booted,
  updated, diagnosed and reset through the dashboard, with an agent on its
  real OS.
- Wake-on-LAN on real NICs.
- The desktop app against a remote server, now possible with the TLS
  admin listener.
- Everything that keeps v0.1.0 to v0.5.0 open.

### v0.5.0 gate: not passed

Outstanding:

- Two physical clients keeping separate game writes, through Windows' own
  initiator after an iBFT boot, with the game disk seen as an extra LUN.
- A running physical client keeping its game version across a publication.
- Launcher and anti-cheat results for named titles
  ([templates](docs/lab/templates/game-compat.md)). None are tested yet.
- Hybrid mode, beyond the written evaluation.
- Everything that keeps v0.2.0 to v0.4.0 open (below). GameDisk rides on the
  system-disk path.

### v0.2.0, v0.3.0 and v0.4.0 gates: not passed

Outstanding beyond v0.1.0:

- Physical Linux and Windows system-disk boot on reference profiles: three
  cold boots each, plus a guest write, flush and reboot check.
- Flush/FUA durability across a power loss, and the remaining v0.3.0 fault
  tests: link loss, power loss, metadata exhaustion, and data exhaustion in
  the default queueing mode. Service kill mid-job, import interruption,
  conflicting reset and data exhaustion have passed in VMs only.
- VHD/VHDX variants checked offline, and the WIM BCD procedure.
- v0.4.0: repeatable improvements on named workloads and hardware, with the
  cache-disabled and cold-cache baselines (BENCHMARKS.md). Nothing has been
  measured yet.

### v0.1.0 gate: not passed

Outstanding:

- Task 5: three physical Linux cold boots, including a BIOS client with a
  vendor PXE ROM, and a recorded Windows 11 iSCSI outcome. These need lab
  hardware and a licensed Windows 11 image. Follow
  [docs/lab/physical-boot.md](docs/lab/physical-boot.md).
