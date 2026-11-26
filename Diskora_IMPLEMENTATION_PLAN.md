# Diskora Implementation Plan

**Status** · Proposed roadmap and execution plan  
**Source** · [Original Diskora implementation plan](../Diskora_IMPLEMENTATION_PLAN.md)  
**Goal** · Build a free, open-source diskless boot and network storage platform for gaming cafés, schools, labs, and other managed fleets.  
**Architecture** · A Rust service manages enrollment, boot policy, images, and jobs. dnsmasq and iPXE deliver the boot chain. Linux LIO and LVM thin volumes handle block I/O and private client writes.  
**Stack** · Rust, Tokio, Axum, Serde, SQLx/SQLite, tracing, dnsmasq, iPXE, LIO, LVM2, and QEMU/KVM. React, TypeScript, Vite, and Tauri enter with the management UI.

## Start here

1. Build the v0.1.0 command-line and network-boot path. Prove that a physical Linux client can start a network-delivered diagnostic environment.
2. Run a separate, manual Windows 11 iSCSI boot experiment on physical hardware. Record the boot path, hardware, OS build, firmware security state, and outcome.
3. Ship v0.1.0 only after the Linux boot and network safety gates pass and the Windows experiment has a recorded outcome. A documented Windows blocker can accompany this lab release.
4. Require successful physical Windows and Linux system-disk boot before publishing the full v0.2.0 diskless milestone. Build image management and durable writeback on that evidence.

[Release roadmap](#release-roadmap) · [Architecture and contracts](#architecture-and-contracts) · [v0.1.0 implementation tasks](#v010-implementation-tasks) · [Physical validation](#physical-validation) · [Production release](#production-release)

## Global constraints

- Start at `0.1.0` on `main`. Target one documented Linux x86-64 LTS server distribution. Windows 11 and Linux x86-64 client support is specific to tested configurations. Legacy PXE is for applicable client profiles. Management starts with a CLI, then adds a browser UI and Tauri where tested.
- Keep core operations local and usable without a Diskora account, subscription, cloud dependency, or artificial client cap. Telemetry is opt-in and off by default.
- Use Apache-2.0 for original code, subject to dependency and distribution review. Operators supply appropriately licensed Windows, WinPE, and games. Record third-party licenses, notices, and applicable source obligations for the actual packages.
- Use mature boot and storage components. A custom Windows driver requires a documented need, a signing plan, and a separate compatibility decision.
- Use real firmware and platform security controls. Record actual Secure Boot, TPM, DMA, IOMMU, and anti-cheat behavior. Publish compatibility only for tested paths.
- Start boot services disabled. Enable ProxyDHCP explicitly on an approved interface and segment that already has DHCP. Dedicated DHCP requires separate opt-in and an approved isolated subnet. Use disposable lab systems and storage for privileged tests.
- Keep install, upgrade, uninstall, and recovery reproducible. Every milestone records versioned evidence and known limitations.

## Release roadmap

| Release | Deliverable | Evidence required to advance |
| --- | --- | --- |
| **0.1.0** | Rust service and CLI, typed config, enrollment, isolated PXE/iPXE, physical Linux diagnostic boot, and Windows iSCSI feasibility | CI and network safety tests pass, physical Linux boot repeats, and Windows outcome is recorded. |
| **0.2.0** | Linux and Windows system-disk boot on reference profiles, restricted LIO/LVM helper, basic private client volumes, immutable image publishing, RAW import/export, and WIM deployment | Both physical OS profiles pass repeated system-disk boot. Failed import preserves the published pointer. Active clients stay pinned during publication. Publish verified VHD/VHDX variants and hardware/driver profiles as applicable. |
| **0.3.0** | Disposable, persistent, and maintenance writeback, snapshots, restore, retention, and pool admission control | Fault tests demonstrate client isolation, unchanged base hashes, preservation of flushed data, and safe reset after verified detach. |
| **0.4.0** | SmartCache and BootStorm with measured kernel caching, bounded admission, fair scheduling, and optional NVMe read cache | Repeatable improvements on named workloads within memory and durability limits. Cache disable and cold-cache baseline are verified. |
| **0.5.0** | GameDisk and GameSync with versioned shared game bases, private writes, staged incremental updates, scheduled promotion, and rollback | Two clients keep separate writes. In-flight clients retain their assigned version. Publish launcher and anti-cheat results for tested titles. Evaluate local-OS hybrid mode for incompatible titles. |
| **0.6.0** | Web dashboard, Tauri packaging, optional Windows/Linux agents, authorized fleet actions, and Diskora Doctor | An operator can provision, boot, update, diagnose, and reset a client through the UI. Verify role enforcement, accessible controls, and recovery after a disconnected event stream. |
| **0.7.0** | Security hardening, real signed boot chain validation, and expanded hardware profiles | Scoped roles, TLS, credential rotation, enrollment audit, helper isolation, supply-chain checks, and a published hardware and boot support matrix. |
| **0.8.0** | Multi-NIC and VLAN deployments, health alerts, backup and restore, and measured QoS where supported | Restore metadata and image data onto an isolated replacement server and boot a restored client. Publish capacity and degraded-link results. |
| **0.9.0** | Performance qualification, fault testing, packaging, and pilot readiness | Archive cold/warm boot results, a 168-hour soak, storage and power-loss results, and install/upgrade/rollback/uninstall evidence. Resolve release-blocking defects. |
| **1.0.0-beta / rc / stable** | Opt-in pilots, stable configuration/API, signed distribution, and production support | Apply the [production release gates](#production-release) in order. |

Native Windows storage server, plugin SDK, additional backends, and production clustering are post-1.0 candidates. Replication and secondary-boot experiments may run during 0.8.0. Any supported failover feature requires independently tested fencing, recovery, and split-brain prevention.

## Architecture and contracts

```mermaid
flowchart LR
    Admin["CLI / web / desktop"] --> API["Unprivileged control plane"]
    API --> DB["SQLite metadata and jobs"]
    API --> Helper["Restricted local storage helper"]
    API --> Boot["PXE / TFTP / HTTP boot"]
    Helper --> Target["Linux LIO iSCSI"]
    Helper --> Volumes["LVM thin volumes"]
    Client["Diskless client"] --> Boot
    Client <-->|Block I/O| Target
    Target --> Volumes
    Volumes --> Disk["Server storage"]
```

### Network and privilege

- Use separate management, boot, and storage listeners or clearly enforced network boundaries. Start the v0.1.0 admin API on loopback only with a bootstrap token from a restricted file. Remote management requires TLS and scoped authentication before exposure. Serve an unauthenticated `/healthz` on the admin listener for minimal liveness.
- dnsmasq provides ProxyDHCP/TFTP on the configured interface. In ProxyDHCP mode the existing DHCP service continues allocating addresses. Boot selection distinguishes native firmware from already-chainloaded iPXE and chooses an architecture-specific bootstrap. [dnsmasq manual](https://thekelleys.org.uk/dnsmasq/docs/dnsmasq-man.html), [iPXE chainloading](https://ipxe.org/howto/chainloading)
- Treat MACs, UUIDs, and iSCSI IQNs as identifiers. Use explicit enrollment, target ACLs, per-client CHAP where supported, and an isolated storage segment. CHAP provides authentication. Use network isolation for baseline transport protection and evaluate IPsec separately. Document the TFTP/PXE trust boundary and authenticate artifact delivery where supported.
- From v0.2.0, the helper accepts typed and allowlisted operations through a permission-controlled local socket with peer identity checks. Restrict operations to Diskora-owned objects in an approved pool and target portal. Resolve ownership from stable backend IDs. Keep secrets out of API responses, caches, logs, and diagnostic bundles. [LIO administration](https://github.com/open-iscsi/targetcli-fb)
- Record security-relevant actions with actor, resource, outcome, timestamp, and correlation ID. Before production, verify role enforcement, input and request limits, credential rotation, signed boot trust on the reference matrix, and a vulnerability-reporting process. [iPXE Secure Boot](https://ipxe.org/secboot), [Microsoft Secure Boot](https://learn.microsoft.com/en-us/windows-hardware/design/device-experiences/oem-secure-boot)

### Metadata, jobs, and storage

| Record | Required contract |
| --- | --- |
| Client and assignment | Stable client ID, unique normalized MAC for v0.1.0, `discovered / enrolled` state, and an optional assignment. Later assignments pin an image version, writeback policy, and optional game version. Runtime status is observed separately. |
| Image and version | Logical image with a published version pointer. A version carries source format, architecture, OS build, virtual size, partition layout, driver profile, BLAKE3 digest, parent, state, and backend ID. States are `draft → validated → published → retired`. |
| Storage session | Client, pinned image version, owned volume/target IDs, state, and timestamps. Keep the desired allocation and live backend observations distinct. |
| Job | Type, state, attempt, progress, stable error code, actor, correlation ID, and request fingerprint. Use `queued / running / succeeded / failed / cancelled`. Cancellation after a backend mutation enters reconciliation before the final outcome is recorded. |
| Snapshot and audit | Snapshots record source, consistency level, ownership, references, and retention. Audit records support tracing a request through its job and backend outcomes. |

- Use SQLite constraints and transactions for metadata. Persist the intended operation and stable object IDs before invoking the helper. Reconcile after restart by inspecting actual LIO/LVM state. If ownership or attachment is unknown, leave the object in place and require recovery.
- Serialize boot, reset, and retirement for the affected volume. Block new attachment before a reset, verify that sessions are gone and the export is disabled under the same ownership boundary, then remove the private volume. Client heartbeat loss alone leaves the storage state unknown. Track references from active sessions and retained snapshots before collecting an image.
- Stage and validate an image before publishing. Flush and verify the staged object, then change the published pointer in one metadata transaction. Existing sessions keep their pinned versions. Maintenance edits use an exclusive writable clone and explicit promotion. RAW/block is the initial runtime format. WIM deployment includes partition preparation, image application, boot files, and licensed operator-provided media. Check VHD/VHDX variants offline before listing support. [Microsoft WIM deployment](https://learn.microsoft.com/en-us/windows-hardware/manufacture/desktop/capture-and-apply-windows-using-a-single-wim?view=windows-11)
- Give each client a private thin volume for writable state. Verify end-to-end flush/FUA durability with the selected LIO, LVM, and device configuration. Mark snapshots crash-consistent until guest quiescing is tested. Monitor data and metadata independently and stop new allocations before either limit is reached. Test and document data-space exhaustion, metadata exhaustion, and active-session recovery. [Linux thin provisioning](https://docs.kernel.org/admin-guide/device-mapper/thin-provisioning.html)
- Back up the SQLite catalog using a consistent SQLite backup mechanism and export images to independent storage. Restore into an empty lab server, verify hashes and references, and boot a restored client. [SQLite Online Backup](https://sqlite.org/backup.html)

### API surface

| Delivery | Interface | Result |
| --- | --- | --- |
| 0.1.0 | `GET /healthz` | `200` and `{"status":"ok"}` when reachable. |
| 0.1.0 | `GET /api/v1/health` | Authenticated readiness. `503` when catalog access or required boot configuration fails. |
| 0.1.0 | `GET /api/v1/clients` | Authenticated client list with stable IDs, enrollment state, and diagnostic assignment. |
| 0.1.0 | `POST /api/v1/clients/{id}/enroll` | Set an existing client to enrolled. Repeat requests preserve the client and its assignment. |
| 0.1.0 | `PUT /api/v1/clients/{id}/assignment` | Set `{"profile":"linux-diagnostic"}` for an enrolled client. Return `409` before enrollment. |
| 0.1.0 | `GET /boot/v1/clients/{mac}.ipxe` | Boot listener only. Serve the approved diagnostic profile. Return a minimal exit script for valid but unassigned clients. Malformed MACs return `400` without a catalog write. |
| 0.2.0 onward | `POST /api/v1/images/import`, `POST /api/v1/images/{id}/publish`, `POST /api/v1/clients/{id}/reset`, `GET /api/v1/jobs/{id}`, `GET /api/v1/events` | Durable jobs for asynchronous operations and authenticated job progress. Add pagination as lists expand. Replays with the same actor, operation, key, and payload return the original job. A changed payload with the same key returns `409`. |

## Review focus

| Failure case | Checkpoint |
| --- | --- |
| A host has multiple interfaces or an existing DHCP service | Task 4 captures which services answer on both lab segments and confirms who issued the lease. |
| A machine reaches iPXE while unenrolled, or iPXE re-enters DHCP | Task 3 checks unassigned responses. Task 4 checks that the iPXE path never sends the firmware bootstrap again. |
| A Windows machine appears to boot using its local drive or reaches WinPE only | Task 5 checks the actual installed OS and system disk with local OS storage disabled. |
| A reboot, reconnect, or stale state overlaps a reset | v0.3.0 tests active sessions and unknown attachment states during restart and reset. |
| Data or metadata fills during writeback | v0.3.0 tests independent pressure thresholds and verifies recovery on disposable volumes. |

## v0.1.0 implementation tasks

The planning folder contains the source document. Start in the actual Diskora repository after inspecting it. The paths below are proposed for a new repository. Use existing equivalents if a project is already initialized.

| Path | Responsibility |
| --- | --- |
| `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml` | Rust workspace and reproducible toolchain/dependencies |
| `apps/server/src/{main,lib,config,db,api,boot}.rs` | Service entry point, shared testable modules, and boot policy |
| `apps/cli/src/main.rs` | `diskora config check`, `diskora status`, and client operations |
| `migrations/0001_clients.sql` | Client discovery, enrollment, and assignment |
| `boot/dnsmasq/`, `boot/ipxe/` | Boot configuration template and bootstrap assets/source instructions |
| `apps/server/tests/`, `tests/boot/` | Portable Rust tests and isolated VM boot harness |
| `docs/lab/`, `README.md`, `CHANGELOG.md`, `LICENSE`, `.github/workflows/ci.yml` | Evidence, setup, release notes, licensing, and portable CI |

### Task 1 · Service and validated configuration

- [ ] Add `apps/server/tests/startup.rs`. Assert `config_check_rejects_invalid_network` for blank interface, out-of-subnet boot address, and dedicated DHCP without explicit opt-in. Also cover an out-of-subnet lease range and proxy mode with a configured lease range. Assert `healthz_is_minimal` returns exactly the liveness object in the API table.
- [ ] Run `cargo test -p diskora-server --test startup`. On a new workspace the target first becomes runnable once minimal manifests and test stubs exist. Verify the behavior tests fail before implementation.
- [ ] Implement `ServerConfig::validate(&self) -> Result<(), ConfigError>` in `config.rs`. Accept `disabled`, `proxy`, and `dedicated` boot modes with `disabled` as the default. Require a configured interface, IPv4 subnet, and in-subnet boot address for enabled modes. Require `allow_dedicated_dhcp = true` and an ordered in-subnet lease range that excludes the boot and gateway addresses for dedicated mode. Reject a lease range in proxy or disabled mode.
- [ ] Wire `diskora config check --config <path>` to parse and validate without starting listeners or changing system state. Exit `0` for valid config and nonzero for invalid config. Wire `diskora-server --config <path>` to validate before listening, serve loopback liveness, and shut down cleanly.
- [ ] Pin the toolchain and dependencies, add README/changelog/license and portable CI, and run `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --all-features -- -D warnings`, and `cargo test --workspace --locked`. Review and commit the working startup slice.

### Task 2 · Enrollment and authenticated operator access

- [ ] Add `apps/server/tests/enrollment.rs`. Assert that two concurrent discoveries with equivalent MAC case produce one client ID, a repeat enroll preserves state, an assignment before enrollment returns `409`, and missing/invalid tokens return `401`. Reopen the database and confirm the same enrolled record and assignment.
- [ ] Run `cargo test -p diskora-server --test enrollment` and record the failing assertions.
- [ ] Add `migrations/0001_clients.sql`, enforce unique normalized MAC and state rules, and implement `ClientStore::discover(&self, mac: MacAddress) -> Result<Client, StoreError>` as one atomic write/read operation. `Client` exposes `id`, `mac`, `state`, and `profile`. Store a normalized lowercase colon-separated MAC.
- [ ] Implement the authenticated health and client endpoints from the API table. Source the lab admin token from a restricted file. Add CLI commands `diskora status`, `diskora clients list`, `diskora clients enroll <id>`, and `diskora clients assign <id> linux-diagnostic` using the same API. Keep token values out of command arguments and logs.
- [ ] Rerun the enrollment tests and workspace checks. Confirm `401`, `409`, and persistence cases pass. Review and commit.

### Task 3 · Boot policy and diagnostic payload

- [ ] Add `apps/server/tests/boot_policy.rs`. Assert that malformed MACs leave the catalog unchanged, a new client and an enrolled but unassigned client each get an exit script, discovery inserts only one record, and an enrolled client gets a diagnostic script after assignment. Assert boot responses use `Cache-Control: no-store` and no admin routes exist on the boot listener.
- [ ] Run `cargo test -p diskora-server --test boot_policy` and record the failing assertions.
- [ ] Implement `BootService::script_for(&self, mac: MacAddress) -> Result<String, BootError>` in `boot.rs` using `ClientStore::discover`. Use server-configured artifact URLs for the assigned profile. Fix the diagnostic kernel and initramfs by checksum and make successful user-space startup print `DISKORA_DIAG_READY` to the configured console.
- [ ] Serve the script through the dedicated boot listener. Keep enabled boot interfaces explicit and keep test fixtures and payload build instructions reproducible.
- [ ] Rerun the boot policy tests and workspace checks. Verify the generated script selects the diagnostic payload only for an enrolled, assigned client. Review and commit.

### Task 4 · Isolated UEFI and Legacy PXE

- [ ] Add `tests/boot/run.sh` and the isolated QEMU/KVM network fixtures using OVMF for UEFI and SeaBIOS for Legacy. The harness uses a fixed guest MAC, triggers a discovery-only first boot, then uses the CLI to enroll and assign the guest before restarting it for the diagnostic boot. First run with boot listeners disabled and require a bounded failure at the discovery step.
- [ ] Integrate the dnsmasq and iPXE assets. Record the exact firmware architecture IDs, filenames, and pinned binaries tested. Use an iPXE-aware DHCP rule to return the HTTP script after chainload. Provide a read-only configuration preview and validate rendered dnsmasq configuration with `dnsmasq --test --conf-file=<rendered-config>`. [dnsmasq manual](https://thekelleys.org.uk/dnsmasq/docs/dnsmasq-man.html), [iPXE user class](https://ipxe.org/cfg/user-class)
- [ ] Run `bash tests/boot/run.sh uefi` and `bash tests/boot/run.sh legacy` on an isolated Linux runner. Require `DISKORA_DIAG_READY` after one bootstrap. Test with a competing lab segment, confirming only the upstream DHCP server assigns leases on the configured ProxyDHCP segment and Diskora emits no responses on the other segment. Test dedicated mode on its own isolated segment.
- [ ] Write install, diagnostics, and uninstall steps in `docs/lab/network-boot.md`. Include packet capture points and expected responses. Uninstall stops services and removes only Diskora-managed config, preserving operator data. Archive the VM evidence and commit.

### Task 5 · Physical boot and release evidence

- [ ] Prepare `docs/lab/physical-boot.md` using the matrix below. Record actual hardware/software versions and collect console, DHCP/HTTP, OS, and LIO evidence as applicable.
- [ ] Boot the Linux diagnostic payload on a physical client and reproduce it on three cold starts. Capture the ready marker and the upstream DHCP lease with no local OS boot available.
- [ ] In a disposable LIO lab, test a licensed physical Windows 11 UEFI system-disk boot. Verify attachment with a scratch volume before the OS experiment. Test the intended deployment path on a disposable dedicated target. Record the firmware-to-OS handoff, iBFT where applicable, boot NIC and driver, and storage attachment after Windows starts. [iPXE SAN boot](https://ipxe.org/cmd/sanboot), [Windows 11 requirements](https://learn.microsoft.com/en-us/windows/whats-new/windows-11-requirements)
- [ ] Write the v0.1.0 gate result in `CHANGELOG.md` with exact test results and the confirmed Windows outcome. Review and commit the evidence and documented limitations. Create the signed `v0.1.0` release tag once its roadmap gate passes. Use a prerelease tag for experimental builds before that gate.

### Physical validation

| Check | Evidence and decision |
| --- | --- |
| Linux diagnostic, v0.1.0 | Three cold starts reach `DISKORA_DIAG_READY` from the network. Attach boot logs and DHCP evidence to the reference hardware record. This qualifies diagnostic network boot. |
| Windows feasibility, v0.1.0 | Record `passed` after three cold boots of the installed Windows OS from the remote system disk with local OS storage disabled and persistent access after OS startup. Record `blocked` after an attempted test with a reproducible failure and last confirmed stage. Record `unverified` if the hardware or licensed image is unavailable. The v0.1.0 gate requires an attempted Windows run. |
| Linux and Windows system-disk boot, v0.2.0 | Each supported physical profile boots three times from the remote system disk and passes one guest write, flush, and reboot check. Record the storage session and OS system-disk evidence. A blocked or unverified Windows profile keeps the full v0.2.0 milestone open. |
| Storage and security follow-up | At v0.3.0, exercise link loss, service kill/restart, power loss, duplicate requests, import interruption, conflicting reset, and independent data/metadata exhaustion. Record surviving flushed data, guest filesystem state, unchanged bases, and client isolation. At v0.7.0, qualify actual firmware trust, signatures, TPM, and exact supported hardware profiles. |

For each run record server distribution and kernel, firmware and boot mode, board, NIC and driver, OS edition/build, security state, topology, image or payload digest, test steps, result, and redacted artifacts. Keep VM results and physical results separately labeled. For a Windows failure identify the last confirmed stage among DHCP, iPXE, target login, firmware handoff, Windows loader, and OS storage initialization.

## Operations and performance

- **SmartCache and BootStorm.** Baseline LIO/LVM and existing kernel caches first. Add safe optional read caching or prefetch after profiling. Pin cache identity to immutable version and block offset. Verify invalidation on relevant mutations, memory-pressure fallback, and bounded fair admission. Track OS image, GameDisk, and writeback budgets and metrics under a global limit. Capture throughput and latency percentiles before and after.
- **GameDisk and GameSync.** Publish immutable base volumes and attach private writable overlays as needed. Stage authorized updater output, verify content, then atomically switch the default version. Keep existing sessions pinned until a safe reboot or maintenance transition. Document drive-mapping and tested titles, launchers, and security compatibility.
- **Management.** Share the React/TypeScript UI and API across web and Tauri. Cover first-run, clients, images, storage, cache, game volumes, updates, snapshots, network, hardware, diagnostics, logs, security, backups, and settings as those features land. Use real metrics, label missing data, and show affected resources before destructive actions. Agents use scoped credentials for telemetry, maintenance, reboot, and shutdown. Wake-on-LAN support follows hardware validation. The original indigo/cyan palette is a design starting point. Verify contrast, keyboard operation, and feedback.
- **Benchmark method.** Document exact versions, topology, storage, and durability mode. Compare matched cache state, image, client count, and write guarantees. Run cold and warm tests separately with at least five baseline runs. Use fio and DiskSpd for representative I/O and measure boot completion rate, firmware-to-ready time, p50/p95/p99 I/O latency, throughput, CPU, RAM, cache hit rate, and pool growth. Save raw runs and scripts in `benchmarks/` and summarize in `BENCHMARKS.md`. [fio](https://github.com/axboe/fio), [Microsoft DiskSpd](https://github.com/microsoft/diskspd)
- **Engineering targets.** On published reference hardware aim for under 256 MiB idle control-plane memory and under 1% idle CPU, under 30 seconds Windows warm boot, under 5 seconds detached disposable reset, over 90% cache hits on a defined repeated working set, and near practical sequential link saturation. Test 10, 25, and up to the 50-client design target when hardware permits. Publish actual counts, bottlenecks, and system-wide resource use. Size deployments from observed peak load, overlay growth, thin metadata, storage endurance, and backup capacity.
- **Comparative claims.** Treat StarDisk PXE, CCBoot, iCafe8, CCU, and Broom as comparison candidates. Verify products and versions for any published comparison. A proposed target is a repeatable 15% or better improvement in median simultaneous warm boot or p95 storage read latency on matched hardware and durability settings, with correctness and resource usage checked. Publish standalone results when comparable products or configurations are unavailable.

## Production release

| Gate | Required proof |
| --- | --- |
| Beta entry | Documented reference hardware and game support, repeatable install, upgrade, rollback, and uninstall, and a verified backup/restore path. Prepare opt-in pilots with rollback and recovery instructions. |
| RC entry | Complete representative pilot workloads and a 168-hour soak. Review fault artifacts for zero observed base mutations or cross-client writes. Verify flushed data survives the qualified faults. Close critical and high release blockers. |
| Stable | Publish tested/experimental/unsupported configuration matrix, API/configuration migration policy, administrator and recovery guides, security reporting, signed artifacts, checksums, SBOM, dependency notices, and applicable source. Review project name availability and distribution permissions before public branding and packaging. |

Run Rust format, lint, and locked workspace tests for each change. When the UI lands, add frozen pnpm install, lint, typecheck, test, and build gates. Keep privileged storage and boot tests on disposable isolated runners. Use signed release tags and store redacted evidence alongside the tested release.

### Proposed planning decisions

- v0.1.0 uses a CLI, loopback management, and a single Linux diagnostic boot profile. Frontend workspace setup starts with v0.6.0.
- Require three cold boots per physical reference profile for the initial repeatability check.
- Run the first LIO/Windows feasibility experiment in a disposable lab. Start the managed production storage adapter with v0.2.0.
