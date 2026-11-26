# Network boot lab guide (v0.1.0)

This guide sets up Diskora's diagnostic network boot on a lab segment, shows
where to capture packets and what each capture should contain, and removes
the setup again. It applies to **lab systems only**. Use a segment you are
approved to run boot services on.

## Boot chain

```
native firmware PXE ──DHCP──▶ upstream DHCP server        (address; proxy mode)
        │           ◀─────── Diskora dnsmasq              (ProxyDHCP: boot info only)
        ├─TFTP─▶ ipxe.efi (UEFI) | undionly.kpxe (BIOS)   (from boot.tftp_root)
        ▼
iPXE  ──DHCP (option 175, user class "iPXE")──▶ Diskora dnsmasq
        │           ◀── http://<boot_address>:8080/boot/v1/entry.ipxe
        ├─HTTP─▶ /boot/v1/entry.ipxe ─chain─▶ /boot/v1/clients/<mac>.ipxe
        │         unknown / unassigned ⇒ "exit" (back to firmware)
        │         enrolled + linux-diagnostic ⇒ kernel + initrd
        ▼
Linux diagnostic initramfs ─▶ prints DISKORA_DIAG_READY on every console
```

**Loop guard.** iPXE always sends option 175. Every bootstrap rule in the
rendered config is tagged `tag:!ipxe`, so a client that is already running
iPXE never receives the bootstrap again. The harness checks this from packet
captures.

**Architecture selection.** Client-architecture (option 93) values are
`0` for BIOS, which gets `undionly.kpxe`, and `7` or `9` for x86-64 UEFI,
which get `ipxe.efi`. In proxy mode these map to the dnsmasq PXE client
system types `x86PC`, `BC_EFI` and `x86-64_EFI`. Other architectures get no
offer.

## Trust boundary

DHCP, ProxyDHCP and TFTP are unauthenticated. Anything on the boot segment can
answer a client or impersonate one. In v0.1.0:

- MACs are identifiers, not credentials. An unknown MAC is only recorded as
  *discovered*. Nothing boots until an operator enrolls and assigns it.
- The boot listener has no admin routes. It serves scripts and the two
  checksum-pinned artifacts, and nothing else.
- The admin API listens on loopback only and needs the bearer token.
- Artifacts are fetched over plain HTTP and are not signed. Keep the boot
  segment isolated. Signed boot (iPXE code signing or Secure Boot) is a
  v0.7.0 item.
- dnsmasq runs as its own instance from `/etc/diskora/dnsmasq.conf`, bound
  to one interface, with DNS disabled (`port=0`) and TFTP restricted to
  `boot.tftp_root`.

## Install (Ubuntu 24.04 lab server)

```sh
sudo apt-get install --no-install-recommends dnsmasq-base ipxe
sudo useradd --system --home /var/lib/diskora --shell /usr/sbin/nologin diskora
sudo useradd --system --no-create-home --shell /usr/sbin/nologin dnsmasq 2>/dev/null || true
sudo install -m 0755 target/release/diskora target/release/diskora-server /usr/bin/
sudo install -d -m 0755 /etc/diskora /var/lib/diskora/tftp /var/lib/diskora/payloads
sudo install -m 0644 /usr/lib/ipxe/undionly.kpxe /usr/lib/ipxe/ipxe.efi /var/lib/diskora/tftp/
head -c 32 /dev/urandom | base64 | sudo install -m 0600 -o diskora /dev/stdin /etc/diskora/admin.token
sudo install -m 0644 config/diskora.example.toml /etc/diskora/diskora.toml
```

Build the payload and paste the printed `[profiles.linux-diagnostic]` block
into `/etc/diskora/diskora.toml`:

```sh
sudo install -m 0644 /boot/vmlinuz-$(uname -r) /tmp/vmlinuz
KERNEL=/tmp/vmlinuz boot/diagnostic/build.sh /tmp/diag
sudo install -m 0644 /tmp/diag/vmlinuz /tmp/diag/initrd /var/lib/diskora/payloads/
```

Next, set `[boot]` to `mode = "proxy"` and fill in `interface`, `subnet` and
`boot_address`. `boot_address` is this server's address on that interface.
Then validate, render, and start the services:

```sh
diskora config check --config /etc/diskora/diskora.toml
diskora boot dnsmasq-config --config /etc/diskora/diskora.toml | sudo tee /etc/diskora/dnsmasq.conf
sudo dnsmasq --test --conf-file=/etc/diskora/dnsmasq.conf      # "syntax check OK."
sudo install -m 0644 boot/systemd/diskora-*.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now diskora-server diskora-dnsmasq
diskora status
```

Boot a client, then enroll and assign it:

```sh
diskora clients list
diskora clients enroll <id>
diskora clients assign <id> linux-diagnostic
```

## Diagnostics: capture points and expected responses

Capture on the server's boot interface:

```sh
sudo tcpdump -ni <boot-if> -w boot.pcap 'udp port 67 or udp port 68 or udp port 4011 or udp port 69 or tcp port 8080'
python3 tests/boot/pcap_dhcp.py summary boot.pcap
python3 tests/boot/pcap_dhcp.py boot boot.pcap --mode proxy --diag \
    --diskora-ip <boot_address> --upstream-ip <dhcp-server> --client-mac <mac>
```

| Stage | Expected on the wire |
| --- | --- |
| Firmware DISCOVER | Client broadcast with vendor class `PXEClient:Arch:<n>` and option 93. No option 175. |
| Address | **Proxy mode:** an OFFER/ACK from the upstream server with `yiaddr` set. Diskora's replies (UDP 67/4011) always have `yiaddr 0.0.0.0`. **Dedicated mode:** Diskora issues the ACK, inside `lease_range`. |
| Bootstrap | One TFTP RRQ for `ipxe.efi` or `undionly.kpxe`. UEFI firmware often sends a `tsize` probe first, so two RRQs is normal. |
| iPXE DHCP | Requests carry option 175 and user class `iPXE`. Diskora's reply names `…/boot/v1/entry.ipxe`. There are no further TFTP RRQs. |
| HTTP | `GET /boot/v1/entry.ipxe`, then `/boot/v1/clients/<mac>.ipxe`. An assigned client then fetches `/artifacts/linux-diagnostic/kernel` and `initrd`. |
| Ready | `DISKORA_DIAG_READY` on the client console. |

A segment Diskora does not serve should show **no** UDP 67/4011/69 or TCP 8080
traffic from the server. Check that with:

```sh
python3 tests/boot/pcap_dhcp.py silent other.pcap --ip <server-ip-on-that-segment>
```

Logs to check:

- `journalctl -u diskora-dnsmasq`: with `log-dhcp`, each request is logged with its tags (`ipxe`, `bios`, `efi64`).
- `journalctl -u diskora-server`: each script decision is logged per client ID and MAC.

## Uninstall

This stops the services and removes only what Diskora installed. The catalog,
payloads and token stay under `/var/lib/diskora` and `/etc/diskora/admin.token`.

```sh
sudo systemctl disable --now diskora-dnsmasq diskora-server
sudo rm -f /etc/systemd/system/diskora-dnsmasq.service /etc/systemd/system/diskora-server.service
sudo systemctl daemon-reload
sudo rm -f /etc/diskora/dnsmasq.conf /usr/bin/diskora /usr/bin/diskora-server
# Operator data, removed only on purpose:
#   /etc/diskora/diskora.toml /etc/diskora/admin.token /var/lib/diskora
```

## Automated harness

`tests/boot/run.sh` runs all of the above inside network namespaces with QEMU
clients. See the header of that script for the topology. CI runs it on
GitHub's Ubuntu 24.04 runners with KVM, and the job artifacts hold the
evidence: configs, logs, pcaps, consoles, `environment.txt` and
`results.jsonl`.

```sh
sudo apt-get install --no-install-recommends qemu-system-x86 ovmf ipxe ipxe-qemu seabios dnsmasq-base tcpdump busybox-static cpio
cargo build --release --locked
sudo install -m 0644 /boot/vmlinuz-$(uname -r) /tmp/vmlinuz && KERNEL=/tmp/vmlinuz boot/diagnostic/build.sh out/diagnostic
sudo DIAG_DIR=$PWD/out/diagnostic tests/boot/run.sh all
```

**VM limits.** QEMU's Legacy NIC option ROM is itself iPXE, so the Legacy
scenario starts at iPXE and never exercises the `undionly.kpxe` TFTP
bootstrap. A physical BIOS client with a vendor PXE ROM covers that path in
Task 5. VM results and physical results are recorded separately.
