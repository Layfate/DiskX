# Security hardening (v0.7.0)

This covers TLS, credential rotation, request limits, the signed boot chain
under UEFI Secure Boot, process isolation, and supply-chain checks. For how
to report a vulnerability, and for the trust boundaries, see
[SECURITY.md](../SECURITY.md).

## TLS

The admin and agent listeners can serve HTTPS (rustls with the `ring`
provider; TLS 1.2 and 1.3):

```toml
[admin]
listen = "192.168.40.10:7480"     # anywhere but loopback needs [admin.tls]
token_file = "/etc/diskora/admin.token"
tls = { cert_file = "/etc/diskora/tls/admin.crt", key_file = "/etc/diskora/tls/admin.key" }

[agents]
listen = "192.168.50.10:7481"
tls = { cert_file = "/etc/diskora/tls/agents.crt", key_file = "/etc/diskora/tls/agents.key" }
```

- The key file must be mode 0600, the same as the token file. Startup
  fails otherwise.
- Certificates are PEM chains. Keys may be PKCS#8, PKCS#1 or SEC1.
- Both files are re-read when either changes, checked at most every 10
  seconds, so a renewed certificate takes effect without a restart. A
  broken replacement is logged, and the previous pair keeps serving.
- Handshakes run off the accept loop with a 10-second deadline, and at most
  256 can be in progress.
- With `[admin.tls]`, `admin.listen` may be any address. Without it, only
  loopback is allowed. With `[agents.tls]`, `allow_plaintext` is not
  needed.

For a lab, or any site without its own CA:

```sh
diskora tls self-signed --cert /etc/diskora/tls/admin.crt --key /etc/diskora/tls/admin.key \
    --san 192.168.40.10 --san diskora.lan          # 127.0.0.1 is always added
```

The CLI trusts exactly the certificate (or CA) in `admin.tls.cert_file`,
and nothing from the system store. An agent needs `ca_file` for an
`https://` server, and also trusts nothing else. The desktop app's CSP
allows plain HTTP only to loopback, so a remote server needs TLS.

## Credential rotation

| Credential | How to rotate | Effect |
| --- | --- | --- |
| Bootstrap token (`admin.token_file`) | `diskora token rotate-bootstrap` writes a new random token atomically (temporary file, fsync, rename, mode 0600). | The server re-reads the file within 5 seconds. The old token stops working. A replacement that fails the strength or permission check is refused, and the old token stays valid. |
| Operator tokens | `diskora operators rotate <id> --token-out <file>`, or the dashboard's Rotate button. | The old token stops working at once. An optional new `expires_at` can be set. |
| Agent credentials | `diskora clients agent-credential <id> --out <file>` again. | It replaces the credential. The old token stops working at once. |
| TLS certificates | Replace the PEM files. | Reloaded within 10 seconds. |
| CHAP secrets | Nothing to do. | A new secret is generated for each storage session. |

Every rotation and revocation is audited.

## Enrollment audit

The audit log records each client's first discovery (`client.discover` by
`boot-listener`, with the MAC). It also records enrollment and assignment
(`client.enroll`, `client.assign`) with the operator's name, and agent
credentials issued and revoked. Refused admin requests are recorded with
outcome `refused`.

## Request limits

| Where | Limit | Response |
| --- | --- | --- |
| Admin API, failed authentication | 10 failures per address, then 1 per 6 seconds | `429 rate_limited` with `Retry-After`. While locked out, even a valid token is refused. Successful requests never count. |
| Boot listener | 20 requests per second per address, bursts of 40, and a 30-second deadline per request | `429`. A booting client makes a handful of requests. |
| Discovery | At most `boot.max_discovered` clients (default 1024) waiting in `discovered` | A new MAC beyond that is served an exit script and not recorded. Known clients are always served. |
| Agent listener | 10 requests per second per address, bursts of 20, a 15-second deadline, and an 8 KiB body | `429` |
| Admin bodies | 16 KiB | `413` |

## Signed boot chain (UEFI Secure Boot)

iPXE as shipped by distributions is not signed, so Secure Boot firmware
refuses it. For Secure Boot clients, a segment can boot through the
distribution's signed chain instead:

```
firmware (Microsoft UEFI CA) ─▶ shim (Microsoft-signed) ─▶ GRUB (distribution-signed)
   ─▶ grub/grub.cfg (TFTP) ─▶ GET /boot/v1/clients/<mac>.grub (Diskora)
   ─▶ kernel (distribution-signed; GRUB verifies it through shim) + initramfs
```

Set it up:

1. Put the signed shim and network GRUB in `tftp_root`. On Ubuntu they come
   from `shim-signed` (`shimx64.efi.signed.latest`) and
   `grub-efi-amd64-signed` (`grubnetx64.efi.signed`). Copy them as
   `shimx64.efi` and `grubx64.efi`. Shim loads `grubx64.efi` from the same
   TFTP directory.
2. Set `bootstrap = { efi_x86_64 = "shimx64.efi" }` under `[boot]`.
3. Render the static GRUB configuration: `diskora boot grub-config >
   <tftp_root>/grub/grub.cfg`. It loads GRUB's `http` module and sources the
   per-client script from the boot listener.
4. Build the diagnostic payload from a kernel signed by the same vendor as
   the GRUB build (`KERNEL=/boot/vmlinuz-$(uname -r) boot/diagnostic/build.sh`
   on Ubuntu).

What this path supports:

- Only the `linux-diagnostic` profile can boot this way.
- GRUB has no iSCSI, so a `system-disk` client on this path is told why and
  sent back to firmware. System disks under Secure Boot need a signed iPXE
  (shim-loaded) or another signed iSCSI-capable loader, which has not been
  tested.
- Unenrolled clients get a GRUB exit script, as on the iPXE path.
- GRUB's HTTP client matches `Content-Length:` case-sensitively, so the
  boot listener sends title-case header names. Without them, GRUB waits for
  a connection close that a keep-alive server never sends.
- GRUB's TCP stack reuses the same source port and initial sequence number
  on every boot, and never closes its connections. The boot listener sets
  aggressive TCP keepalive (3 s idle, then 2 probes at 1 s) so the
  connection a rebooted client left behind is reset within seconds.
  Without it, the next boot's connection is refused.

The `secureboot` scenario of `tests/boot/run.sh` checks this in VMs, with
Secure Boot enforced in OVMF (`OVMF_CODE_4M.secboot.fd` with Microsoft keys
enrolled):

1. Unsigned `ipxe.efi` is fetched by the firmware and refused. Nothing
   reaches the boot listener, and no client is cataloged.
2. Shim, then GRUB, then Diskora's GRUB script. The client is discovered
   through the signed chain.
3. After enrollment, three cold boots of the signed Ubuntu kernel reach
   `DISKORA_DIAG_READY`.
4. The same kernel with its signature removed (`sbattach --remove`) is
   fetched, and is not booted.

Each run records the signers of shim, GRUB, kernel and iPXE in
`signatures.txt`. This is VM evidence, not a firmware qualification. Real
firmware trust, TPM measurements and DMA/IOMMU settings belong to the
physical [support matrix](support-matrix.md).

## Process isolation

| Unit | Runs as | Confinement |
| --- | --- | --- |
| `diskora-server` | `diskora`, no capabilities | `CapabilityBoundingSet=` (empty), `ProtectSystem=strict`, private `/tmp` and devices, kernel and clock protection, `@system-service` syscalls minus `@privileged`, `UMask=0027`, read-only `/etc/diskora` |
| `diskora-helper` | root, limited capability set | `CapabilityBoundingSet` cut down to device-mapper/configfs administration (`CAP_SYS_ADMIN`, `CAP_SYS_RAWIO`, `CAP_DAC_*`, `CAP_FOWNER`, `CAP_CHOWN`, `CAP_MKNOD`, `CAP_IPC_LOCK`, `CAP_SYS_RESOURCE`). Also `@system-service` syscalls without clock/debug/module/reboot/swap, `AF_UNIX` and `AF_NETLINK` only, and no kernel module loading (the `modprobe` steps run before the sandbox applies, marked `+`). Peer UID checks on its socket, and Diskora-owned objects only. |
| `diskora-dnsmasq` | root, then `dnsmasq` | Network capabilities and set-UID only, `ProtectSystem=strict`, private devices, read-only TFTP root |
| `diskora-agent` | root (needed for reboot/poweroff) | No listening socket, `ProtectSystem=strict`, and kernel protection |

The helper's directives that cannot be used, and why:

- `PrivateDevices`: it needs device-mapper nodes.
- `ProtectKernelTunables`: it makes `/sys/kernel/config` read-only, which
  LIO needs.
- `PrivateNetwork`: LIO portals live in the host's network namespace.

The storage rehearsal (`tests/storage/rehearse.sh`) runs the real helper
under its unit's own directives through `systemd-run`, against a real LVM
thin pool and LIO. Only `PrivateTmp` and `ProtectHome` are left out,
because the lab keeps its files under `/tmp` and its binaries in the
checkout. Every storage scenario then runs against that confined helper.
Its first run caught a real problem: `ProtectSystem=full` made `/etc`
read-only, so LVM could not archive volume-group metadata. The unit now
allows writes to `/etc/lvm/archive` and `/etc/lvm/backup`. CI also holds each unit to a ceiling on
`systemd-analyze security`'s exposure score.

## Supply chain

- `deny.toml`: `cargo deny check` for licenses (permissive, plus MPL-2.0 for
  the desktop app's WebView stack), RustSec advisories, banned crates (no
  OpenSSL or native-tls; rustls with ring is the only TLS stack), and
  sources (crates.io only). It runs in CI for the server workspace and the
  desktop app.
- `pnpm audit --prod` for the dashboard and desktop dependencies.
- CycloneDX SBOMs for the Rust workspace (`cargo cyclonedx`) and the
  dashboard (`cdxgen`), uploaded with each CI run.
- Every GitHub Action is pinned to a full commit SHA. Dependabot proposes
  weekly updates for Cargo, npm and Actions.
- Lockfiles are committed. CI installs with `--locked` and
  `--frozen-lockfile`.

Signed release artifacts and attestations are part of the v1.0.0 release
work ([docs/release.md](release.md)).
