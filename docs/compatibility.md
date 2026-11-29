# Compatibility and migration policy (from 1.0.0)

Diskora follows [Semantic Versioning](https://semver.org/). From 1.0.0 on,
this page says what each kind of release may change. Before 1.0.0, any
release may break anything, and the CHANGELOG says what did.

## What is covered

| Interface | Where it is defined |
| --- | --- |
| Admin API v1 | [api/v1.md](api/v1.md). `tests/api_surface.rs` keeps it equal to the server's route and policy table |
| Agent API v1 and boot listener v1 | [api/v1.md](api/v1.md#other-stable-interfaces) |
| Configuration files | `diskora.toml`, `helper.toml`, `agent.toml` (the examples in `config/`) |
| The catalog | `migrations/`, locked by `migrations/CHECKSUMS` |
| CLI commands, flags and `--json` output | `diskora --help` |
| Packages | File locations, the `diskora` account, unit names ([upgrade.md](upgrade.md)) |

Not covered: the helper socket protocol (internal; the server and helper
always come from the same package), log messages, human-readable CLI
output, the dashboard's look, and error *messages* (error *codes* are
covered).

## Patch releases (1.0.x)

Patch releases fix bugs and security issues. They keep the API, the
configuration and the catalog schema, and add no migration. Upgrading and
rolling back are just a package install.

## Minor releases (1.x.0)

Minor releases are additive:

- **API.** New routes, new optional request fields, new response fields,
  and new event types. Existing routes keep their method, path, required
  role and meaning. Clients must ignore response fields they do not know.
  A route is removed only in a major release. Before that, it is marked
  deprecated in api/v1.md and the CHANGELOG for at least one minor release.
- **Configuration.** New keys, always optional, with defaults that keep
  the old behavior. Unknown keys are still rejected, so a configuration
  written for a newer minor release fails `diskora config check` on an
  older one instead of being silently ignored. A key is renamed or removed
  only in a major release. Until then, the old name keeps working and
  `config check` warns about it.
- **Catalog.** New migrations may be added; released ones never change. A
  new migration must keep everything an older 1.x server reads valid, so a
  [rollback](upgrade.md#rollback) to the catalog copy works. The server
  copies the catalog before migrating it, and refuses a catalog from a
  newer release.
- **Order of upgrades.** Upgrade the server first, then agents, and CLIs
  on other machines. Request bodies with unknown fields are rejected, so a
  newer agent may send a field an older server refuses. An older agent or
  CLI keeps working against a newer server.
- **Defaults.** A changed default that alters behavior counts as a breaking
  change, unless it closes a security hole. The CHANGELOG says so either
  way.

## Major releases (2.0.0)

A major release may remove deprecated routes and keys, and move the API to
`/api/v2`. `/api/v1` keeps working for at least one major release after
`/api/v2` appears. The CHANGELOG has an upgrade section, and a direct
upgrade is supported only from the last minor release of the previous
major.

## Security exceptions

A fix for a vulnerability may break compatibility in any release, when
keeping the old behavior would leave users exposed. The CHANGELOG and the
advisory say what changed and why.
