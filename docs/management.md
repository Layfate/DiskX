# Management: dashboard, desktop app, roles, agents and Doctor (v0.6.0)

This covers the web dashboard, the Tauri desktop app, operator roles, the
optional client agents and their fleet actions, and Diskora Doctor.

Status: tested against the in-memory storage backend, and in a browser
against the `devserver` example. No agent has run on a physical client yet,
and Wake-on-LAN has not been tried on hardware. See [Evidence](#evidence).

## Dashboard

`diskora-server` serves the built dashboard at `/ui/` on the admin
listener when `admin.ui_dir` points at it:

```toml
[admin]
listen = "127.0.0.1:7480"
token_file = "/etc/diskora/admin.token"
ui_dir = "/usr/share/diskora/ui"
```

In this release the admin listener is loopback only, so open the dashboard
on the server itself, or through an SSH tunnel:

```sh
ssh -L 7480:127.0.0.1:7480 admin@diskora-server
# then browse to http://127.0.0.1:7480/ui/
```

Sign in with an operator token, or with the bootstrap token from
`admin.token_file`. The token is kept in the browser tab's session storage
and goes out only as a bearer header. Signing out or closing the tab drops
it.

What the dashboard covers:

| Page | What it does |
| --- | --- |
| Overview | Readiness, client counts, agents online, thin-pool usage against its limits, and Doctor's open problems. |
| Clients | Every discovered client. Enroll a client, assign a profile (system disk with image and writeback, or the Linux diagnostic), see its storage session and who is logged in, take snapshots, reset its storage, run fleet actions, and manage its agent credential. |
| Images | Create images, import versions (RAW, VHD, VHDX, WIM), stage incremental game updates, publish, retire and roll back. |
| Jobs | Live job progress, errors, and cancellation. |
| Doctor | All checks with what to do about each, and a support-bundle download. |
| Audit | The audit trail: actor, action, outcome, resource and detail. |
| Operators | Admins only: create operators, rotate tokens, revoke. |

Destructive actions open a confirmation that names what is affected:
reset, rollback, retire, revoke, reboot and shutdown. Cancel has focus, so a
stray Enter backs out, and Escape closes the dialog. Controls the
signed-in role cannot use are not shown, and the server refuses them
anyway.

### Live updates and recovery

The dashboard follows `GET /api/v1/events`, a server-sent event stream,
and reloads what it shows when an event arrives. Each event has the ID
`<epoch>-<seq>`. The epoch changes each time the server starts.

- When the stream drops, a banner says so, the last data stays on screen,
  and the dashboard reconnects with backoff (0.5 s, 1 s, 2 s, 5 s, then
  every 10 s).
- On reconnect it sends `Last-Event-ID`. The server replays what was missed
  (it keeps the last 1024 events), or sends `resync` when it cannot. A
  changed epoch in the opening `hello` event also means a restarted server.
  Either way, the dashboard reloads everything.
- With no data for 45 seconds (the server sends a keep-alive every 15), the
  dashboard treats the stream as dead and reconnects.

### Development

```sh
cd web
pnpm install --frozen-lockfile
pnpm build
cargo run -p diskora-server --example devserver -- --ui web/dist   # from the repo root
```

The `devserver` example is a whole Diskora server on loopback with
in-memory storage and a temporary catalog. It prints its URLs and
bootstrap token as one JSON line. Its control listener stands in for lab
hardware: an initiator logging in or out, and writing a RAW source file to
import. It is for development and tests only. `pnpm dev` serves the
dashboard with hot reload and proxies `/api` to it.

Checks: `pnpm lint` (including `jsx-a11y` strict rules), `pnpm typecheck`,
`pnpm test` (unit tests), and `pnpm e2e` (Playwright against the
devserver; run `pnpm build` first).

## Desktop app

`desktop/` wraps the same dashboard in a Tauri window. On the sign-in screen
you enter the server URL as well as the token. The server must allow the
app's origin:

```toml
[admin]
allowed_origins = ["tauri://localhost", "http://tauri.localhost"]
```

The app has no Tauri permissions: no shell, no file system, no plugins. Its
content security policy allows connections to loopback over HTTP and to any
host over HTTPS only, so a token never goes in clear text to a remote
server.

```sh
cd desktop
pnpm install --frozen-lockfile
pnpm tauri build          # .msi/.exe on Windows, .deb/.AppImage on Linux
```

Building needs the Rust toolchain, plus WebView2 on Windows (present on
Windows 11) or `libwebkit2gtk-4.1-dev` on Linux.

## Roles

Each admin request is made by a principal. The bootstrap token from
`admin.token_file` is always `admin`. Operator tokens are created through
the API, and each carries one role:

| Role | Can |
| --- | --- |
| `viewer` | Read everything except operator accounts and support bundles. |
| `operator` | Everything a viewer can. Enroll, assign, import, publish, retire, roll back, snapshot, restore, reset, cancel jobs, run fleet actions, and download support bundles. |
| `admin` | Everything an operator can. Manage operators, issue and revoke agent credentials, reconcile storage, attach or detach the read cache, and adopt or forget unknown sessions and game disks. |

Every admin route has an explicit entry in the policy table
(`apps/server/src/access.rs`). A route missing from the table is refused
for everyone with `403 policy_missing`. A refusal for a role that is too
low is `403 forbidden`, and it is written to the audit log with outcome
`refused`.

Operator tokens look like `dsko_` followed by 64 hex digits. The catalog
stores only their SHA-256, and a token is shown once, when it is created or
rotated. Tokens may expire (`expires_at`), and revocation is final.

```sh
diskora operators create alice --role operator --token-out alice.token   # mode 0600, never printed
diskora operators list
diskora operators rotate <id> --token-out alice.new.token                # the old token stops at once
diskora operators revoke <id>
diskora --token-file alice.token clients list                            # act as alice
```

Jobs and audit entries record the operator's name as the actor. The
bootstrap token is recorded as `bootstrap`.

## Agents and fleet actions

An agent is optional. It runs on a client's OS and holds a credential for
exactly that one enrolled client. On each heartbeat it reports its
hostname, OS and version, uptime, and whether the system disk is iSCSI or
local. It then collects the actions an operator queued for that client.
The agent opens no listening socket. It never sees another client's
actions, and cannot complete them.

| Action | Carried out by | Notes |
| --- | --- | --- |
| `reboot` | the agent | Scheduled 5 seconds out (`shutdown /r /t 5` on Windows, a `systemd-run` timer on Linux), so the agent can report that it started. |
| `shutdown` | the agent | The same, with power-off. |
| `wake` | the server | A Wake-on-LAN magic packet, sent as a UDP broadcast to port 9 of the boot subnet from `boot.boot_address`. Recorded as `succeeded` when sent; whether the client woke is not observed. Not tested on hardware. |

An action is `queued`, then `delivered` (collected by the agent), then
`succeeded` or `failed`. An action nobody collects within
`action_ttl_seconds` becomes `expired`. A queued action can be cancelled,
but one already delivered cannot. Every request and every agent report is
audited. Reports are recorded with the actor `agent:<client id>`.

A missing heartbeat says nothing about storage. A client whose agent is
silent may still be logged in to its target, and a reset still waits for a
verified detach.

### Server side

```toml
[agents]
listen = "192.168.50.10:7481"   # an address on the management segment
heartbeat_seconds = 30
action_ttl_seconds = 600
allow_plaintext = true          # required: this release has no TLS here
```

The agent listener has no TLS in this release, so an agent token can be
read by anyone on the segment. Keep the listener on an isolated management
segment. `allow_plaintext = true` must be set explicitly, or the
configuration is refused.

```sh
diskora clients agent-credential <client-id> --out pc-01.token   # admin; replaces any earlier one
diskora clients revoke-agent <client-id>
diskora clients action <client-id> reboot|shutdown|wake
diskora clients actions <client-id>
diskora fleet
```

### Linux client

```sh
install -m 0755 diskora-agent /usr/bin/diskora-agent
install -d -m 0750 /etc/diskora
install -m 0600 pc-01.token /etc/diskora/agent.token
install -m 0644 config/agent.example.toml /etc/diskora/agent.toml   # set server
diskora-agent --once        # one heartbeat; prints "heartbeat accepted"
install -m 0644 boot/systemd/diskora-agent.service /etc/systemd/system/
systemctl enable --now diskora-agent
```

### Windows client

There is no Windows service wrapper yet. Run the agent at startup as
SYSTEM with Task Scheduler:

```bat
mkdir C:\ProgramData\Diskora
copy diskora-agent.exe "C:\Program Files\Diskora\diskora-agent.exe"
copy pc-01.token C:\ProgramData\Diskora\agent.token
copy agent.example.toml C:\ProgramData\Diskora\agent.toml
rem edit server, and set token_file = 'C:\ProgramData\Diskora\agent.token'
icacls C:\ProgramData\Diskora\agent.token /inheritance:r /grant:r SYSTEM:R Administrators:R
"C:\Program Files\Diskora\diskora-agent.exe" --once
schtasks /create /tn "Diskora agent" /sc onstart /ru SYSTEM /rl highest ^
  /tr "\"C:\Program Files\Diskora\diskora-agent.exe\""
```

Set `execute = false` in `agent.toml` to roll an agent out for telemetry
only. It then reports reboot and shutdown as failed with `execution
disabled`.

## Diskora Doctor

`GET /api/v1/doctor` (viewer), `diskora doctor`, and the dashboard's Doctor
page all run the same read-only checks. Each check gives a status (`ok`,
`warn`, `fail` or `skip`), a summary, and, when something is wrong, what to
do about it:

| Check | Looks at |
| --- | --- |
| `catalog.integrity` | SQLite `quick_check`. |
| `boot.listener` | Boot enabled and serving, or why not. |
| `storage.helper` | The helper answers. |
| `storage.pool.data`, `storage.pool.metadata` | Usage against `max_*_percent`: warn at 90% of the limit, fail at the limit. |
| `storage.cache` | An attached read cache is writethrough with no dirty blocks. |
| `storage.unknown` | Sessions and game disks left in an unknown state. |
| `storage.orphans` | Diskora-named volumes missing from the catalog. |
| `jobs.failed`, `jobs.long_running` | Failures in the last day, and jobs running over an hour. |
| `fleet.agents` | Agents with a credential that have not reported in three intervals. |
| `access.operators` | Operator tokens that have expired or expire within 7 days. |

`diskora doctor` exits nonzero when any check fails. `diskora doctor --bundle
out.json` also saves a support bundle, as does the dashboard's download
button (operator role). The bundle holds the report and the
configuration's non-secret facts. It also holds clients, fleet runtime,
live sessions (without CHAP), pool status, the last 50 jobs, the last 200
audit entries, and operator names and roles. It holds no token and no
CHAP secret: the catalog stores only token digests, and the tests check the
bundle for every secret they create.

## Evidence

On the Windows 11 dev host, with Rust 1.100.0 and Node 24:

- `apps/server/tests/management.rs`, 6 tests:
  - Every admin route has a policy, checked for each role and without a
    token.
  - Viewer, operator and admin boundaries.
  - Audit attribution and recorded refusals, and the job actor.
  - Token rotation, expiry and revocation.
  - Event replay after a disconnect, and `resync` for an unknown epoch.
  - Agents acting only for their own client: delivery, completion, expiry,
    cancellation, Wake-on-LAN and revocation.
  - Doctor's warn and fail thresholds, and a support bundle with no secrets.

  A mutation check removed one route from the policy table, and then
  disabled the role comparison. The matching test failed each time.
- `apps/agent/tests/agent.rs`, 4 tests: the real agent against the real
  agent listener on loopback. They cover a heartbeat, a reboot carried out
  through a recording executor, disabled execution, a revoked credential,
  and a malformed token.
- Web unit tests (Vitest), 8 tests: the SSE parser, reconnection with
  `Last-Event-ID`, a reload after a restart, backoff after HTTP errors, role
  gating, and the confirmation dialog.
- Playwright against the devserver, in Chromium, 4 tests:
  - An operator provisions, boots, updates, diagnoses and resets a client
    entirely through the dashboard.
  - A viewer sees no controls, and the server answers 403 anyway.
  - Keyboard-only operation.
  - Recovery after the server stops and restarts while the dashboard's
    stream is cut.

  axe-core reports no serious or critical WCAG 2.1 A/AA violations on the
  overview, clients, images, client, doctor, reset dialog and audit views.
  A mutation check disabled the dashboard's resync handling, and the
  recovery test failed.

Not tested: an agent on a physical Windows or Linux client, Wake-on-LAN on
real NICs, the desktop app against a remote server (which needs the TLS
listener planned for v0.7.0), and screen readers beyond what axe checks.
