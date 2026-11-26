#!/usr/bin/env python3
"""DHCP / ProxyDHCP / TFTP / boot-HTTP evidence from a lab packet capture.

Standard library only. Reads classic libpcap files with Ethernet framing
(what `tcpdump -i <bridge> -w` writes).

  pcap_dhcp.py summary  CAP                     JSON event list + facts
  pcap_dhcp.py silent   CAP --ip IP [--mac MAC] no DHCP/TFTP/HTTP from host
  pcap_dhcp.py answered CAP --server-ip IP --client-mac MAC [--only]
                        server offered the client an address (OFFER or ACK)
  pcap_dhcp.py boot     CAP --diskora-ip IP --client-mac MAC --mode proxy|dedicated
                        [--upstream-ip IP] [--range START END]
                        [--bootstrap FILE ...] [--entry-url URL] [--diag]

Exit status 0 when every check passes, 1 with one line per failure.
"""

import argparse
import ipaddress
import json
import struct
import sys

DHCP_TYPES = {1: "DISCOVER", 2: "OFFER", 3: "REQUEST", 4: "DECLINE",
              5: "ACK", 6: "NAK", 7: "RELEASE", 8: "INFORM"}
DHCP_PORTS = {67, 68, 4011}
HTTP_PORT = 8080


def read_pcap(path):
    with open(path, "rb") as f:
        header = f.read(24)
        if len(header) < 24:
            return
        magic = header[:4]
        if magic in (b"\xd4\xc3\xb2\xa1", b"\x4d\x3c\xb2\xa1"):
            endian = "<"
        elif magic in (b"\xa1\xb2\xc3\xd4", b"\xa1\xb2\x3c\x4d"):
            endian = ">"
        else:
            raise SystemExit(f"{path}: not a classic pcap file")
        nanos = magic in (b"\x4d\x3c\xb2\xa1", b"\xa1\xb2\x3c\x4d")
        linktype = struct.unpack(endian + "I", header[20:24])[0]
        if linktype != 1:
            raise SystemExit(f"{path}: linktype {linktype}, expected Ethernet (1)")
        while True:
            rec = f.read(16)
            if len(rec) < 16:
                return
            sec, frac, incl, _orig = struct.unpack(endian + "IIII", rec)
            data = f.read(incl)
            if len(data) < incl:
                return
            yield sec + frac / (1e9 if nanos else 1e6), data


def mac_str(b):
    return ":".join(f"{x:02x}" for x in b)


def parse_dhcp(payload):
    if len(payload) < 240 or payload[236:240] != b"\x63\x82\x53\x63":
        return None
    op = payload[0]
    xid = struct.unpack(">I", payload[4:8])[0]
    yiaddr = str(ipaddress.IPv4Address(payload[16:20]))
    siaddr = str(ipaddress.IPv4Address(payload[20:24]))
    chaddr = mac_str(payload[28:34])
    sname = payload[44:108].split(b"\0", 1)[0].decode("latin-1")
    file_ = payload[108:236].split(b"\0", 1)[0].decode("latin-1")
    opts = {}
    i = 240
    while i < len(payload):
        code = payload[i]
        if code == 0:
            i += 1
            continue
        if code == 255 or i + 1 >= len(payload):
            break
        ln = payload[i + 1]
        opts.setdefault(code, payload[i + 2:i + 2 + ln])
        i += 2 + ln
    arch = None
    if 93 in opts and len(opts[93]) >= 2:
        arch = [struct.unpack(">H", opts[93][j:j + 2])[0]
                for j in range(0, len(opts[93]) - 1, 2)]
    msg = DHCP_TYPES.get(opts.get(53, b"\0")[0], "?") if 53 in opts else "BOOTP"
    bootfile = file_ or (opts[67].split(b"\0", 1)[0].decode("latin-1") if 67 in opts else "")
    return {
        "op": "request" if op == 1 else "reply",
        "msg": msg,
        "xid": f"{xid:08x}",
        "chaddr": chaddr,
        "yiaddr": yiaddr,
        "siaddr": siaddr,
        "sname": sname,
        "bootfile": bootfile,
        "client_arch": arch,
        "vendor_class": opts[60].decode("latin-1") if 60 in opts else None,
        "user_class": opts[77].decode("latin-1", "replace") if 77 in opts else None,
        "ipxe_175": 175 in opts,
        "server_id": str(ipaddress.IPv4Address(opts[54])) if 54 in opts and len(opts[54]) == 4 else None,
        "pxe_vendor_43": 43 in opts,
    }


def events(path):
    out = []
    for ts, frame in read_pcap(path):
        if len(frame) < 14:
            continue
        src_mac, dst_mac = mac_str(frame[6:12]), mac_str(frame[0:6])
        etype = struct.unpack(">H", frame[12:14])[0]
        off = 14
        if etype == 0x8100 and len(frame) >= 18:
            etype = struct.unpack(">H", frame[16:18])[0]
            off = 18
        if etype != 0x0800 or len(frame) < off + 20:
            continue
        ihl = (frame[off] & 0x0F) * 4
        proto = frame[off + 9]
        src_ip = str(ipaddress.IPv4Address(frame[off + 12:off + 16]))
        dst_ip = str(ipaddress.IPv4Address(frame[off + 16:off + 20]))
        l4 = off + ihl
        base = {"t": round(ts, 6), "src_mac": src_mac, "dst_mac": dst_mac,
                "src_ip": src_ip, "dst_ip": dst_ip}
        if proto == 17 and len(frame) >= l4 + 8:
            sport, dport = struct.unpack(">HH", frame[l4:l4 + 4])
            payload = frame[l4 + 8:]
            base.update(sport=sport, dport=dport)
            if sport in DHCP_PORTS or dport in DHCP_PORTS:
                dhcp = parse_dhcp(payload)
                if dhcp:
                    out.append({**base, "kind": "dhcp", **dhcp})
                    continue
            if dport == 69 and len(payload) >= 4 and payload[1] == 1:
                fname = payload[2:].split(b"\0", 1)[0].decode("latin-1")
                out.append({**base, "kind": "tftp_rrq", "file": fname,
                            "options": payload[2:].split(b"\0")[2:-1:2] != []})
                continue
            out.append({**base, "kind": "udp"})
        elif proto == 6 and len(frame) >= l4 + 20:
            sport, dport = struct.unpack(">HH", frame[l4:l4 + 4])
            data_off = (frame[l4 + 12] >> 4) * 4
            payload = frame[l4 + data_off:]
            base.update(sport=sport, dport=dport)
            if dport == HTTP_PORT and payload[:4] == b"GET ":
                line = payload.split(b"\r\n", 1)[0].decode("latin-1")
                out.append({**base, "kind": "http_get", "path": line.split(" ")[1] if " " in line else line})
            elif sport == HTTP_PORT or dport == HTTP_PORT:
                out.append({**base, "kind": "http"})
    return out


def facts(evs):
    leases = [e for e in evs if e["kind"] == "dhcp" and e["msg"] == "ACK" and e["yiaddr"] != "0.0.0.0"]
    return {
        "dhcp_servers": sorted({e["src_ip"] for e in evs if e["kind"] == "dhcp" and e["op"] == "reply"}),
        "lease_issuers": sorted({e["src_ip"] for e in leases}),
        "leases": sorted({(e["chaddr"], e["yiaddr"], e["src_ip"]) for e in leases}),
        "client_arch_seen": sorted({a for e in evs if e["kind"] == "dhcp" and e["op"] == "request"
                                    for a in (e["client_arch"] or [])}),
        "tftp_rrq": [(e["src_ip"], e["dst_ip"], e["file"]) for e in evs if e["kind"] == "tftp_rrq"],
        "http_gets": [e["path"] for e in evs if e["kind"] == "http_get"],
    }


def cmd_summary(args):
    evs = events(args.pcap)
    print(json.dumps({"events": evs, "facts": facts(evs)}, indent=1, default=list))
    return 0


def cmd_silent(args):
    failures = []
    for e in events(args.pcap):
        from_host = e["src_ip"] == args.ip or (args.mac and e["src_mac"] == args.mac.lower())
        if not from_host:
            continue
        sport = e.get("sport")
        if e["kind"] in ("dhcp", "tftp_rrq") or sport in DHCP_PORTS or sport == 69 \
                or (e["kind"].startswith("http") and sport == HTTP_PORT):
            failures.append(f"t={e['t']}: {e['kind']} from {e['src_ip']}:{sport} -> {e['dst_ip']}")
        elif e["kind"] == "udp" and args.ip and e["src_ip"] == args.ip:
            # TFTP data comes from an ephemeral port.
            failures.append(f"t={e['t']}: UDP from {e['src_ip']}:{sport} -> {e['dst_ip']}:{e.get('dport')}")
    return report(failures, f"silent: {args.ip or ''} {args.mac or ''} sent no boot traffic")


def is_boot_server_echo(e, granted):
    """A PXE boot-server ACK on UDP 4011 answers a client that already holds
    an address and echoes that address in yiaddr. It allocates nothing, as long
    as the address is one a DHCP server (port 67) granted to that client and
    the reply goes to that address."""
    return (e["sport"] == 4011 and e["msg"] == "ACK"
            and e["yiaddr"] in granted.get(e["chaddr"], set())
            and e["dst_ip"] == e["yiaddr"])


def allocations(dhcp_events):
    """Replies that offer or grant an address: every address-bearing reply
    except boot-server echoes."""
    replies = [e for e in dhcp_events if e["op"] == "reply" and e["yiaddr"] != "0.0.0.0"]
    granted = {}
    for e in replies:
        if e["sport"] == 67 and e["msg"] == "ACK":
            granted.setdefault(e["chaddr"], set()).add(e["yiaddr"])
    return [e for e in replies if not is_boot_server_echo(e, granted)]


def cmd_answered(args):
    """The server offered an address to the client; with --only, no other host
    offered an address to anyone on this segment."""
    evs = allocations([e for e in events(args.pcap) if e["kind"] == "dhcp"])
    failures = []
    mine = [e for e in evs if e["src_ip"] == args.server_ip and e["chaddr"] == args.client_mac.lower()]
    if not mine:
        failures.append(f"{args.server_ip} never offered an address to {args.client_mac}")
    if args.only:
        others = sorted({e["src_ip"] for e in evs} - {args.server_ip})
        if others:
            failures.append(f"addresses also offered by {others}")
    msgs = sorted({e["msg"] for e in mine})
    return report(failures, f"answered: {args.server_ip} -> {args.client_mac} ({', '.join(msgs)})")


def cmd_boot(args):
    evs = events(args.pcap)
    mac = args.client_mac.lower()
    failures = []
    dhcp = [e for e in evs if e["kind"] == "dhcp"]
    client_reqs = [e for e in dhcp if e["op"] == "request" and e["chaddr"] == mac]
    if not client_reqs:
        return report([f"no DHCP requests from {mac}"], "")

    ipxe_xids = {e["xid"] for e in client_reqs if e["ipxe_175"] or (e["user_class"] or "").find("iPXE") >= 0}
    fw_reqs = [e for e in client_reqs if e["xid"] not in ipxe_xids]
    ipxe_reqs = [e for e in client_reqs if e["xid"] in ipxe_xids]
    replies = [e for e in dhcp if e["op"] == "reply" and e["chaddr"] == mac]
    diskora_replies = [e for e in replies if e["src_ip"] == args.diskora_ip]
    allocs = allocations(replies)
    leases = [e for e in allocs if e["msg"] == "ACK"]
    client_ips = {e["yiaddr"] for e in leases}

    # Who assigns addresses.
    if not leases:
        failures.append(f"{mac} never received a lease")
    if args.mode == "proxy":
        for e in allocs:
            if e["src_ip"] == args.diskora_ip:
                failures.append(f"Diskora assigned {e['yiaddr']} in proxy mode ({e['msg']} t={e['t']})")
        if args.upstream_ip:
            bad = {e["src_ip"] for e in leases} - {args.upstream_ip}
            if bad:
                failures.append(f"leases issued by {sorted(bad)}, expected only upstream {args.upstream_ip}")
    else:
        bad = {e["src_ip"] for e in leases} - {args.diskora_ip}
        if bad:
            failures.append(f"leases issued by {sorted(bad)}, expected only Diskora {args.diskora_ip}")
        if args.range:
            lo, hi = (ipaddress.IPv4Address(a) for a in args.range)
            for ip in client_ips:
                if not lo <= ipaddress.IPv4Address(ip) <= hi:
                    failures.append(f"lease {ip} outside configured range {args.range}")
    if not diskora_replies:
        failures.append(f"Diskora ({args.diskora_ip}) sent no DHCP replies to {mac}")

    # Boot files offered per phase.
    for e in diskora_replies:
        if e["xid"] in ipxe_xids and e["bootfile"] and e["bootfile"] in args.bootstrap:
            failures.append(f"bootstrap {e['bootfile']} offered to an iPXE request (xid {e['xid']}): loop risk")
        if e["xid"] not in ipxe_xids and e["bootfile"].startswith("http"):
            failures.append(f"HTTP URL offered to native firmware (xid {e['xid']})")

    # Ordering: after iPXE's first DHCP, firmware PXE never starts again and the
    # bootstrap is never fetched again.
    rrqs = [e for e in evs if e["kind"] == "tftp_rrq"
            and (e["src_ip"] in client_ips or not client_ips) and e["file"] in args.bootstrap]
    if ipxe_reqs:
        first_ipxe = min(e["t"] for e in ipxe_reqs)
        if args.diag:
            late_fw = [e for e in fw_reqs if e["t"] > first_ipxe]
            if late_fw:
                failures.append(f"native firmware DHCP re-entered after iPXE started (t={late_fw[0]['t']})")
        late_rrq = [e for e in rrqs if e["t"] > first_ipxe]
        if late_rrq:
            failures.append(f"bootstrap fetched again after iPXE started (t={late_rrq[0]['t']})")
    elif args.diag:
        failures.append("no iPXE DHCP request seen (option 175 / user class iPXE)")

    gets = [e["path"] for e in evs if e["kind"] == "http_get" and e["dst_ip"] == args.diskora_ip]
    if args.diag:
        want = [f"/boot/v1/clients/{mac}.ipxe",
                "/boot/v1/artifacts/linux-diagnostic/kernel",
                "/boot/v1/artifacts/linux-diagnostic/initrd"]
        for path in want:
            if path not in gets:
                failures.append(f"no HTTP GET {path}")

    detail = {
        "firmware_requests": len(fw_reqs),
        "ipxe_requests": len(ipxe_reqs),
        "client_arch": sorted({a for e in client_reqs for a in (e["client_arch"] or [])}),
        "firmware_vendor_class": sorted({e["vendor_class"] for e in fw_reqs if e["vendor_class"]}),
        "ipxe_vendor_class": sorted({e["vendor_class"] for e in ipxe_reqs if e["vendor_class"]}),
        "leases": sorted({(e["yiaddr"], e["src_ip"]) for e in leases}),
        "diskora_bootfiles": sorted({(("ipxe" if e["xid"] in ipxe_xids else "firmware"), e["msg"], e["sport"], e["bootfile"])
                                     for e in diskora_replies}),
        "bootstrap_rrq": len(rrqs),
        "bootstrap_rrq_with_options": sum(1 for e in rrqs if e["options"]),
        "http_gets": gets,
    }
    print(json.dumps(detail, default=list))
    return report(failures, f"boot: {mac} checks passed")


def report(failures, ok_message):
    if failures:
        for f in failures:
            print(f"FAIL: {f}")
        return 1
    if ok_message:
        print(f"OK: {ok_message}")
    return 0


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = p.add_subparsers(dest="cmd", required=True)
    s = sub.add_parser("summary")
    s.add_argument("pcap")
    s.set_defaults(fn=cmd_summary)
    s = sub.add_parser("silent")
    s.add_argument("pcap")
    s.add_argument("--ip")
    s.add_argument("--mac")
    s.set_defaults(fn=cmd_silent)
    s = sub.add_parser("answered")
    s.add_argument("pcap")
    s.add_argument("--server-ip", required=True)
    s.add_argument("--client-mac", required=True)
    s.add_argument("--only", action="store_true")
    s.set_defaults(fn=cmd_answered)
    s = sub.add_parser("boot")
    s.add_argument("pcap")
    s.add_argument("--diskora-ip", required=True)
    s.add_argument("--client-mac", required=True)
    s.add_argument("--mode", choices=["proxy", "dedicated"], required=True)
    s.add_argument("--upstream-ip")
    s.add_argument("--range", nargs=2, metavar=("START", "END"))
    s.add_argument("--bootstrap", nargs="+", default=["undionly.kpxe", "ipxe.efi"])
    s.add_argument("--diag", action="store_true", help="expect a full diagnostic boot")
    s.set_defaults(fn=cmd_boot)
    args = p.parse_args()
    sys.exit(args.fn(args))


if __name__ == "__main__":
    main()
