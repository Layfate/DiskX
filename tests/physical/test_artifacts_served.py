#!/usr/bin/env python3
"""Unit tests for artifacts_served.py."""

import json
import os
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import artifacts_served as a  # noqa: E402

PCAP = json.dumps({"leases": [["192.168.50.123", "192.168.50.2"]]}) + "\nboot: 52:54:00:d5:00:01 checks passed\n"
PREFIX = "2026-11-27T10:00:00.000000+00:00 lab diskora-server[812]: 2026-11-27T10:00:00.000000Z  INFO diskora_server::boot: "


def line(peer, path, status=200, nbytes=None):
    tail = f" bytes={nbytes}" if nbytes is not None else ""
    return f"{PREFIX}boot request peer={peer} path={path} status={status}{tail}\n"


GOOD = [
    line("192.168.50.123:49152", "/boot/v1/entry.ipxe", nbytes=90),
    line("192.168.50.123:49153", a.KERNEL, nbytes=1000),
    line("192.168.50.123:49154", a.INITRD, nbytes=200),
]


class ArtifactsServed(unittest.TestCase):
    def test_full_fetch_by_leased_address_passes(self):
        ok, why = a.check(PCAP, GOOD, 1000, 200)
        self.assertTrue(ok, why)

    def test_short_transfer_fails(self):
        lines = GOOD[:2] + [line("192.168.50.123:49154", a.INITRD, nbytes=199)]
        ok, why = a.check(PCAP, lines, 1000, 200)
        self.assertFalse(ok)
        self.assertIn("initrd", why)

    def test_other_client_does_not_count(self):
        lines = [l.replace("192.168.50.123", "192.168.50.124") for l in GOOD]
        self.assertFalse(a.check(PCAP, lines, 1000, 200)[0])

    def test_error_status_does_not_count(self):
        lines = [GOOD[0], line("192.168.50.123:1", a.KERNEL, 503, 1000), GOOD[2]]
        self.assertFalse(a.check(PCAP, lines, 1000, 200)[0])

    def test_missing_lease_fails(self):
        ok, why = a.check("FAIL: no DHCP requests from 52:54:00:d5:00:01\n", GOOD, 1000, 200)
        self.assertFalse(ok)
        self.assertIn("no client lease", why)

    def test_log_line_without_bytes_is_ignored(self):
        lines = [line("192.168.50.123:1", a.KERNEL), GOOD[2]]
        self.assertFalse(a.check(PCAP, lines, 1000, 200)[0])


if __name__ == "__main__":
    unittest.main()
