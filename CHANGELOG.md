# Changelog

All notable changes to Diskora. Versions follow [Semantic Versioning](https://semver.org/).
Each release records the evidence behind its gate. Untested paths are not claimed.

## [Unreleased] (toward 0.1.0)

### Added

- **Task 1: service and validated configuration.** Typed TOML config, with boot
  disabled by default. Validation rejects: a blank or invalid interface; an
  out-of-subnet or reserved boot address; dedicated DHCP without
  `allow_dedicated_dhcp = true`; an out-of-subnet, reversed, or overlapping
  lease range; a lease range outside dedicated mode; a non-loopback admin
  listener; and unknown keys. `diskora config check` validates without
  starting anything. `diskora-server` validates before binding and shuts down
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
  busybox initramfs that prints `DISKORA_DIAG_READY`.

### Evidence

- `cargo test --workspace --locked` passes 29 tests, all on Windows 11 (dev
  host, Rust 1.100.0):
  - 6 unit tests
  - 7 `startup` tests
  - 7 `enrollment` tests
  - 7 `boot_policy` tests
  - 2 CLI end-to-end tests (discover → enroll → assign → diagnostic script
    over real loopback sockets)
- Mutation check: disabling the dedicated-DHCP opt-in, the lease-range
  exclusion, the enrollment precondition, token checking, the assignment gate
  in boot policy, or `no-store` each makes the corresponding suite fail.
- `cargo fmt --check` and `cargo clippy -D warnings` are clean.
- **Not yet run:** the Linux CI job, `boot/diagnostic/build.sh` on a real
  Linux host, any dnsmasq/iPXE/QEMU boot (Task 4), and any physical boot
  (Task 5).

### v0.1.0 gate: not passed

Outstanding:

- Task 4: dnsmasq/iPXE integration and the isolated UEFI and Legacy QEMU
  harness.
- Task 5: three physical Linux cold boots, and a recorded Windows 11 iSCSI
  outcome.
