# Diskora

Free, open-source diskless boot and network storage for gaming cafés, schools,
labs, and other managed fleets. Local-first: no account, subscription, cloud
dependency, or client cap.

> **Status: pre-release (working toward 0.1.0).** This release covers the Rust
> service, CLI, enrollment, and boot policy for one Linux diagnostic profile.
> The PXE → iPXE → HTTP boot chain is verified in VMs (UEFI and Legacy, with
> ProxyDHCP and dedicated DHCP) but not yet on physical hardware. It does not
> yet boot an operating system from network storage. See
> [the implementation plan](Diskora_IMPLEMENTATION_PLAN.md) for the roadmap and
> [CHANGELOG.md](CHANGELOG.md) for what each gate has actually proven.

## How it fits together

```
firmware PXE ──ProxyDHCP/TFTP (dnsmasq)──▶ iPXE ──HTTP──▶ diskora-server boot listener
                                                           │  GET /boot/v1/clients/{mac}.ipxe
operator ──diskora CLI──▶ admin API (127.0.0.1 only) ──────┤
                                                           ▼
                                                     SQLite catalog
```

- **diskora-server** runs two listeners:
  - **admin** (loopback only): `GET /healthz`, plus the bearer-token API under `/api/v1`.
  - **boot** (on `boot.boot_address`, only when boot is enabled): iPXE scripts and checksum-pinned diagnostic artifacts. It has no admin routes.
- A client is **discovered** the first time it requests a script. It gets a script that exits back to firmware until an operator **enrolls** it and **assigns** it `linux-diagnostic`.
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

## Admin API (v0.1.0)

| Method and path | Auth | Result |
| --- | --- | --- |
| `GET /healthz` | none | `{"status":"ok"}` |
| `GET /api/v1/health` | bearer | `200` ready, or `503` when the catalog or required boot config fails |
| `GET /api/v1/clients` | bearer | `{"clients":[{"id","mac","state","profile"}]}` |
| `POST /api/v1/clients/{id}/enroll` | bearer | Idempotent. Preserves an existing assignment |
| `PUT /api/v1/clients/{id}/assignment` | bearer | Body `{"profile":"linux-diagnostic"}`. Returns `409 client_not_enrolled` before enrollment |

Errors look like `{"error":{"code":"…","message":"…"}}`. Codes are stable.

Boot listener: `GET /boot/v1/entry.ipxe` (chains by `${netX/mac}`),
`GET /boot/v1/clients/{mac}.ipxe`, and
`GET /boot/v1/artifacts/linux-diagnostic/{kernel,initrd}`. A malformed MAC
returns `400` without a catalog write. Every response sets
`Cache-Control: no-store`. Each request is logged as `boot request` with the
peer address, path, status, and bytes sent.

## Layout

| Path | Contents |
| --- | --- |
| `apps/server` | `diskora-server` binary and library (config, catalog, API, boot policy) |
| `apps/cli` | `diskora` operator CLI |
| `migrations/` | SQLite schema |
| `boot/diagnostic/` | Diagnostic initramfs `/init` and reproducible build script |
| `boot/systemd/` | `diskora-server` and `diskora-dnsmasq` units |
| `tests/boot/` | Namespace/QEMU boot harness and packet-capture analyzer |
| `tests/iscsi/` | Disposable LIO lab targets, scratch LUN builder, and the iSCSI sanboot rehearsal |
| `tests/physical/` | Evidence recorder for physical boot runs |
| `docs/lab/` | Network-boot and physical-boot lab guides, record template, and archived boot evidence |
| `config/` | Example configuration |

## License

Apache-2.0. See [LICENSE](LICENSE). Operators supply appropriately licensed
Windows, WinPE, and game media.
