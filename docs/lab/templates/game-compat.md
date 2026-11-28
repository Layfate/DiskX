# Game compatibility record

One record per title, configuration and run. Copy this file to
`docs/lab/evidence/games-<date>/<title>-<run>.md`, fill in every field, and
attach the evidence. Write `not recorded` rather than leaving a field blank.
Label VM runs and physical runs separately. A failure is a result: record
the last step that worked and the exact message.

## Title

| Field | Value |
| --- | --- |
| Title and edition | |
| Game version / build | |
| Store or launcher, and its version | |
| Anti-cheat (name and version, if shown) | |
| DRM or account requirement | |

## Configuration

| Field | Value |
| --- | --- |
| Run type | physical / VM |
| Mode | diskless (game disk on LUN 1-7) / hybrid (local OS) |
| Client hardware record | link to `templates/hardware-record.md` copy |
| Windows edition and build | |
| Secure Boot / TPM / VBS / HVCI | on / off for each |
| Diskora commit and server version | |
| System image and version (BLAKE3) | |
| Game image and version (BLAKE3) | |
| Game disk writeback | disposable / persistent / maintenance |
| LUN and drive letter seen in Windows | |
| Network (NIC, driver, link speed) | |

## Steps and results

| Step | Result (pass / fail / not run) | Detail or exact message |
| --- | --- | --- |
| Windows sees the game disk (Disk Management, online) | | |
| Drive letter as assigned in the system image | | |
| Launcher starts and signs in | | |
| Launcher recognizes the installed title (no re-download) | | |
| Title starts to its main menu | | |
| Anti-cheat initializes (online mode) | | |
| Ten minutes of play, including a match or session online | | |
| Game writes (settings, saves, shader cache) after a reboot, as the writeback mode says | | |
| Launcher update on a maintenance game disk, then `games promote` | | |
| Second client on the same version at the same time | | |

## Evidence

- Boot script and `boot request` log lines for the run.
- `diskora games list <client>` and `diskora images show <game>` (JSON).
- Screenshots or logs of the launcher and anti-cheat messages, redacted of
  account names.
- For failures: the last confirmed step, and whether a reboot or a game disk
  reset changed the outcome.

## Verdict

`works` / `works with limits (say which)` / `fails (say where)` /
`not tested`, for exactly this configuration.
