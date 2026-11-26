#!/usr/bin/env python3
"""Unit tests for pcap_dhcp.py using synthetic captures.

    python3 tests/boot/test_pcap_dhcp.py
"""

import ipaddress
import os
import struct
import subprocess
import sys
import tempfile
import unittest

TOOL = os.path.join(os.path.dirname(os.path.abspath(__file__)), "pcap_dhcp.py")

CLIENT = "52:54:00:d5:00:01"
UPSTREAM = ("192.168.50.2", "02:00:00:00:00:02")
DISKORA = ("192.168.50.10", "02:00:00:00:00:10")
LEASED = "192.168.50.120"
ENTRY = "http://192.168.50.10:8080/boot/v1/entry.ipxe"


def mac(s):
    return bytes(int(x, 16) for x in s.split(":"))


def ip(s):
    return ipaddress.IPv4Address(s).packed


def csum(data):
    if len(data) % 2:
        data += b"\0"
    s = sum(struct.unpack(f"!{len(data) // 2}H", data))
    s = (s >> 16) + (s & 0xFFFF)
    s += s >> 16
    return ~s & 0xFFFF


def ipv4(src, dst, proto, payload):
    hdr = struct.pack("!BBHHHBBH4s4s", 0x45, 0, 20 + len(payload), 0, 0, 64, proto, 0, ip(src), ip(dst))
    hdr = hdr[:10] + struct.pack("!H", csum(hdr)) + hdr[12:]
    return hdr + payload


def eth(src_mac, dst_mac, payload):
    return mac(dst_mac) + mac(src_mac) + b"\x08\x00" + payload


def udp_frame(src_mac, src, sport, dst, dport, payload, dst_mac="ff:ff:ff:ff:ff:ff"):
    u = struct.pack("!HHHH", sport, dport, 8 + len(payload), 0) + payload
    return eth(src_mac, dst_mac, ipv4(src, dst, 17, u))


def tcp_frame(src_mac, src, sport, dst, dport, payload, dst_mac="02:00:00:00:00:10"):
    t = struct.pack("!HHIIBBHHH", sport, dport, 1, 0, 5 << 4, 0x18, 65535, 0, 0) + payload
    return eth(src_mac, dst_mac, ipv4(src, dst, 6, t))


def dhcp(op, msgtype, xid, chaddr, yiaddr="0.0.0.0", file_=b"", opts=()):
    body = struct.pack("!BBBBIHH4s4s4s4s", op, 1, 6, 0, xid, 0, 0,
                       ip("0.0.0.0"), ip(yiaddr), ip("0.0.0.0"), ip("0.0.0.0"))
    body += mac(chaddr) + b"\0" * 10 + b"\0" * 64 + file_.ljust(128, b"\0")
    body += b"\x63\x82\x53\x63" + bytes([53, 1, msgtype])
    for code, value in opts:
        body += bytes([code, len(value)]) + value
    return body + b"\xff"


def firmware_opts(arch=7):
    return [(60, b"PXEClient:Arch:%05d:UNDI:003016" % arch), (93, struct.pack("!H", arch))]


def ipxe_opts(arch=7):
    return firmware_opts(arch) + [(77, b"iPXE"), (175, b"\x01\x01\x01")]


def rrq(name):
    return b"\x00\x01" + name.encode() + b"\0octet\0tsize\x000\0"


def http_get(path):
    return f"GET {path} HTTP/1.1\r\nHost: x\r\n\r\n".encode()


def write_pcap(path, frames):
    with open(path, "wb") as f:
        f.write(struct.pack("<IHHiIII", 0xA1B2C3D4, 2, 4, 0, 0, 65535, 1))
        for i, frame in enumerate(frames):
            f.write(struct.pack("<IIII", 1000 + i, 0, len(frame), len(frame)))
            f.write(frame)


def good_uefi_boot(bootstrap_again=False, diskora_lease=False, fw_again=False, url_to_firmware=False):
    """Firmware PXE -> ipxe.efi over TFTP -> iPXE DHCP -> HTTP chain."""
    up_mac, up_ip = UPSTREAM[1], UPSTREAM[0]
    dk_mac, dk_ip = DISKORA[1], DISKORA[0]
    f = []
    f.append(udp_frame(CLIENT, "0.0.0.0", 68, "255.255.255.255", 67, dhcp(1, 1, 0x1111, CLIENT, opts=firmware_opts())))
    f.append(udp_frame(up_mac, up_ip, 67, "255.255.255.255", 68, dhcp(2, 2, 0x1111, CLIENT, LEASED)))
    f.append(udp_frame(dk_mac, dk_ip, 67, "255.255.255.255", 68,
                       dhcp(2, 2, 0x1111, CLIENT, LEASED if diskora_lease else "0.0.0.0",
                            ENTRY.encode() if url_to_firmware else b"",
                            opts=[(60, b"PXEClient"), (43, b"\x06\x01\x08")])))
    f.append(udp_frame(up_mac, up_ip, 67, "255.255.255.255", 68, dhcp(2, 5, 0x1111, CLIENT, LEASED)))
    f.append(udp_frame(dk_mac, dk_ip, 4011, LEASED, 4011, dhcp(2, 5, 0x1111, CLIENT, file_=b"ipxe.efi")))
    f.append(udp_frame(CLIENT, LEASED, 1024, dk_ip, 69, rrq("ipxe.efi"), dk_mac))
    f.append(udp_frame(CLIENT, LEASED, 1025, dk_ip, 69, rrq("ipxe.efi"), dk_mac))
    # iPXE
    f.append(udp_frame(CLIENT, "0.0.0.0", 68, "255.255.255.255", 67, dhcp(1, 1, 0x2222, CLIENT, opts=ipxe_opts())))
    f.append(udp_frame(up_mac, up_ip, 67, "255.255.255.255", 68, dhcp(2, 5, 0x2222, CLIENT, LEASED)))
    f.append(udp_frame(dk_mac, dk_ip, 67, "255.255.255.255", 68, dhcp(2, 2, 0x2222, CLIENT, file_=ENTRY.encode())))
    if bootstrap_again:
        f.append(udp_frame(CLIENT, LEASED, 1026, dk_ip, 69, rrq("ipxe.efi"), dk_mac))
    if fw_again:
        f.append(udp_frame(CLIENT, "0.0.0.0", 68, "255.255.255.255", 67, dhcp(1, 1, 0x3333, CLIENT, opts=firmware_opts())))
    for path in ["/boot/v1/entry.ipxe", f"/boot/v1/clients/{CLIENT}.ipxe",
                 "/boot/v1/artifacts/linux-diagnostic/kernel", "/boot/v1/artifacts/linux-diagnostic/initrd"]:
        f.append(tcp_frame(CLIENT, LEASED, 40000, dk_ip, 8080, http_get(path)))
    return f


class AnalyzerTest(unittest.TestCase):
    def run_tool(self, frames, *args):
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "cap.pcap")
            write_pcap(path, frames)
            proc = subprocess.run([sys.executable, TOOL, args[0], path, *args[1:]],
                                  capture_output=True, text=True)
            return proc.returncode, proc.stdout + proc.stderr

    def boot(self, frames, *extra):
        return self.run_tool(frames, "boot", "--mode", "proxy", "--diskora-ip", DISKORA[0],
                             "--upstream-ip", UPSTREAM[0], "--client-mac", CLIENT, *extra)

    def test_good_proxy_boot_passes(self):
        code, out = self.boot(good_uefi_boot(), "--diag")
        self.assertEqual(code, 0, out)
        self.assertIn('"bootstrap_rrq": 2', out)
        self.assertIn('"client_arch": [7]', out)

    def test_bootstrap_refetch_after_ipxe_fails(self):
        code, out = self.boot(good_uefi_boot(bootstrap_again=True), "--diag")
        self.assertEqual(code, 1)
        self.assertIn("bootstrap fetched again", out)

    def test_firmware_reentry_fails_diag(self):
        code, out = self.boot(good_uefi_boot(fw_again=True), "--diag")
        self.assertEqual(code, 1)
        self.assertIn("re-entered", out)

    def test_diskora_lease_in_proxy_fails(self):
        code, out = self.boot(good_uefi_boot(diskora_lease=True))
        self.assertEqual(code, 1)
        self.assertIn("Diskora assigned", out)

    def test_url_to_firmware_fails(self):
        code, out = self.boot(good_uefi_boot(url_to_firmware=True))
        self.assertEqual(code, 1)
        self.assertIn("HTTP URL offered to native firmware", out)

    def test_missing_http_fails_diag(self):
        frames = [fr for fr in good_uefi_boot() if b"artifacts/linux-diagnostic/kernel" not in fr]
        code, out = self.boot(frames, "--diag")
        self.assertEqual(code, 1)
        self.assertIn("no HTTP GET /boot/v1/artifacts/linux-diagnostic/kernel", out)

    def test_dedicated_rejects_other_lease_issuer(self):
        code, out = self.run_tool(good_uefi_boot(), "boot", "--mode", "dedicated",
                                  "--diskora-ip", DISKORA[0], "--client-mac", CLIENT)
        self.assertEqual(code, 1)
        self.assertIn("expected only Diskora", out)

    def test_silent_detects_diskora_traffic(self):
        code, out = self.run_tool(good_uefi_boot(), "silent", "--ip", DISKORA[0])
        self.assertEqual(code, 1)
        self.assertIn("FAIL", out)

    def test_silent_passes_without_diskora_traffic(self):
        frames = [fr for fr in good_uefi_boot() if mac(DISKORA[1]) not in fr[6:12]
                  and ip(DISKORA[0]) not in fr[14 + 12:14 + 16]]
        code, out = self.run_tool(frames, "silent", "--ip", DISKORA[0], "--mac", DISKORA[1])
        self.assertEqual(code, 0, out)

    def proxy_4011(self, yiaddr, dst):
        """iPXE's boot-server REQUEST (xid 0, from its leased address) and
        dnsmasq's 4011 ACK, as captured from the Legacy run."""
        request = udp_frame(CLIENT, LEASED, 68, DISKORA[0], 4011,
                            dhcp(1, 3, 0, CLIENT, opts=ipxe_opts(0)), DISKORA[1])
        reply = udp_frame(DISKORA[1], DISKORA[0], 4011, dst, 68,
                          dhcp(2, 5, 0, CLIENT, yiaddr, ENTRY.encode(), opts=[(60, b"PXEClient")]))
        return [request, reply]

    def test_boot_server_echo_is_not_an_allocation(self):
        # dnsmasq's 4011 ACK echoes the address the upstream server granted.
        code, out = self.boot(good_uefi_boot() + self.proxy_4011(LEASED, LEASED), "--diag")
        self.assertEqual(code, 0, out)

    def test_boot_server_ack_with_other_address_fails(self):
        code, out = self.boot(good_uefi_boot() + self.proxy_4011("192.168.50.99", "192.168.50.99"))
        self.assertEqual(code, 1)
        self.assertIn("Diskora assigned 192.168.50.99", out)

    def test_boot_server_echo_without_upstream_grant_fails(self):
        frames = [fr for fr in good_uefi_boot() if not (mac(UPSTREAM[1]) == fr[6:12])]
        code, out = self.boot(frames + self.proxy_4011(LEASED, LEASED))
        self.assertEqual(code, 1)
        self.assertIn("Diskora assigned", out)

    def test_answered_by_offer_alone(self):
        # UEFI PXE declines an offer without boot info: OFFER, no ACK.
        frames = [
            udp_frame(CLIENT, "0.0.0.0", 68, "255.255.255.255", 67, dhcp(1, 1, 0x1, CLIENT, opts=firmware_opts())),
            udp_frame(UPSTREAM[1], UPSTREAM[0], 67, "255.255.255.255", 68, dhcp(2, 2, 0x1, CLIENT, LEASED)),
        ]
        code, out = self.run_tool(frames, "answered", "--server-ip", UPSTREAM[0], "--client-mac", CLIENT, "--only")
        self.assertEqual(code, 0, out)
        self.assertIn("OFFER", out)

    def test_answered_only_rejects_second_server(self):
        code, out = self.run_tool(good_uefi_boot(diskora_lease=True), "answered",
                                  "--server-ip", UPSTREAM[0], "--client-mac", CLIENT, "--only")
        self.assertEqual(code, 1)
        self.assertIn("also offered by ['192.168.50.10']", out)

    def test_answered_fails_without_reply(self):
        code, out = self.run_tool(good_uefi_boot(), "answered", "--server-ip", "192.168.50.99",
                                  "--client-mac", CLIENT)
        self.assertEqual(code, 1)

    def test_summary_reports_facts(self):
        code, out = self.run_tool(good_uefi_boot(), "summary")
        self.assertEqual(code, 0, out)
        self.assertIn('"lease_issuers": [\n   "192.168.50.2"', out)


if __name__ == "__main__":
    unittest.main()
