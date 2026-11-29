# Security policy

## Reporting a vulnerability

Please report suspected vulnerabilities privately, through GitHub's
**Report a vulnerability** button on this repository's Security tab
(private vulnerability reporting). Do not open a public issue.

Include what you found, the affected version or commit, how to reproduce it,
and what an attacker could do with it. You will get an acknowledgement within
7 days and an assessment within 30. Fixes are released as soon as they are
ready, with credit to you unless you prefer otherwise. Please give us a
reasonable time to release a fix before disclosing it.

## Supported versions

Diskora is pre-release. Only the latest commit on `main` receives security
fixes. Once 1.0.0 ships, the latest minor release of the current major
version is supported.

## Scope and trust boundaries

What Diskora defends, and what it relies on the network for:

- **Admin API.** Loopback only, unless `[admin.tls]` is configured. Every
  request needs a bearer token: the bootstrap token from a mode-0600 file,
  or an operator token, stored only as a SHA-256 digest. Each route has an
  explicit role. Ten failed attempts from one address lock that address out
  for a while.
- **Agent listener.** Agent tokens are bound to one enrolled client. Without
  `[agents.tls]`, tokens cross the network in clear text, and the listener
  must be on an isolated management segment (`allow_plaintext = true`).
- **Boot listener and TFTP.** Unauthenticated by design: firmware and iPXE
  cannot authenticate. Anyone on the boot segment can ask for a boot script,
  so the catalog records new clients only up to `boot.max_discovered`, and
  requests are rate-limited per address. Payloads are pinned by SHA-256 on
  the server side. Integrity on the wire depends on the segment, or on UEFI
  Secure Boot with the signed shim and GRUB chain
  ([docs/security.md](docs/security.md)).
- **iSCSI.** Per-session CHAP and explicit initiator ACLs authenticate
  logins. CHAP does not encrypt, so the storage segment must be isolated.
- **diskora-helper.** The only root process. It accepts typed requests from
  allowed UIDs over a Unix socket, and acts only on Diskora-owned objects in
  one pool and on one portal.

Out of scope: physical access to the server, a compromised operator
account, and attacks on the operator-supplied OS images and games.
