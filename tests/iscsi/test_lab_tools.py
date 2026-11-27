#!/usr/bin/env python3
"""Unit tests for lio_lab.py (offline parts) and mkscratch.py. No root needed."""

import io
import os
import struct
import sys
import tempfile
import unittest
from contextlib import redirect_stderr

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import lio_lab  # noqa: E402
import mkscratch  # noqa: E402


def exits(fn, *args):
    with redirect_stderr(io.StringIO()) as err, unittest.TestCase().assertRaises(SystemExit):
        fn(*args)
    return err.getvalue()


class PortalAndNames(unittest.TestCase):
    def test_portal_default_port(self):
        self.assertEqual(lio_lab.parse_portal("192.168.80.1"), ("192.168.80.1", 3260))
        self.assertEqual(lio_lab.parse_portal("10.0.0.5:3261"), ("10.0.0.5", 3261))

    def test_portal_rejects_wildcard_and_junk(self):
        self.assertIn("every interface", exits(lio_lab.parse_portal, "0.0.0.0"))
        exits(lio_lab.parse_portal, "lab-server")
        exits(lio_lab.parse_portal, "10.0.0.5:http")
        exits(lio_lab.parse_portal, "10.0.0.5:70000")

    def test_names_are_confined(self):
        self.assertEqual(lio_lab.check_name("win11-a"), "win11-a")
        for bad in ("", "Win11", "../x", "a" * 33, "-x"):
            exits(lio_lab.check_name, bad)
        self.assertEqual(lio_lab.target_iqn("x"), "iqn.2026-11.invalid.diskora:lab-x")
        self.assertEqual(lio_lab.backstore_name("x"), "diskora-lab-x")

    def test_iqn_shape(self):
        lio_lab.check_iqn("iqn.1991-05.com.microsoft:desktop-abc")
        exits(lio_lab.check_iqn, "eui.0123456789abcdef")
        exits(lio_lab.check_iqn, "iqn.2026-11.x y")

    def test_sizes(self):
        self.assertEqual(lio_lab.parse_size("64M"), 64 * 1024 ** 2)
        self.assertEqual(lio_lab.parse_size("40g"), 40 * 1024 ** 3)
        exits(lio_lab.parse_size, "lots")


class Chap(unittest.TestCase):
    def write(self, text, mode=0o600):
        fd, path = tempfile.mkstemp()
        os.write(fd, text.encode())
        os.close(fd)
        os.chmod(path, mode)
        self.addCleanup(os.unlink, path)
        return path

    def test_reads_user_and_secret(self):
        self.assertEqual(lio_lab.read_chap(self.write("lab\nabcdefghijkl\n")), ("lab", "abcdefghijkl"))
        self.assertIsNone(lio_lab.read_chap(None))

    def test_secret_length_is_windows_compatible(self):
        exits(lio_lab.read_chap, self.write("lab\nshort\n"))
        exits(lio_lab.read_chap, self.write("lab\n" + "x" * 17 + "\n"))

    @unittest.skipIf(os.name != "posix", "file modes")
    def test_rejects_readable_secret_file(self):
        self.assertIn("chmod 0600", exits(lio_lab.read_chap, self.write("lab\nabcdefghijkl\n", 0o644)))


class IpxeScripts(unittest.TestCase):
    def test_sanboot_script(self):
        s = lio_lab.ipxe_script("win11", ("192.168.80.1", 3260), "iqn.2026-11.invalid.diskora:c1",
                                ("lab", "abcdefghijkl"), "sanboot")
        self.assertTrue(s.startswith("#!ipxe\n"))
        self.assertIn("set initiator-iqn iqn.2026-11.invalid.diskora:c1\n", s)
        self.assertIn("set username lab\nset password abcdefghijkl\n", s)
        self.assertIn("sanboot --keep iscsi:192.168.80.1::::iqn.2026-11.invalid.diskora:lab-win11 || goto failed", s)
        self.assertNotIn("--no-describe", s)  # Windows needs the iBFT

    def test_attach_script_keeps_drive_for_next_boot_device(self):
        s = lio_lab.ipxe_script("win11", ("10.0.0.1", 3261), "iqn.2026-11.invalid.diskora:c1", None, "attach")
        self.assertIn("sanhook --drive 0x80 iscsi:10.0.0.1::3261::iqn.2026-11.invalid.diskora:lab-win11", s)
        self.assertIn("set keep-san 1\nexit\n", s)
        self.assertNotIn("username", s)


class BootSector(unittest.TestCase):
    def test_layout(self):
        sector = mkscratch.boot_sector()
        self.assertEqual(len(sector), 512)
        self.assertEqual(sector[510:], b"\x55\xaa")
        self.assertIn(mkscratch.HANDOFF.rstrip(b"\0"), sector)
        self.assertIn(mkscratch.FAILED.rstrip(b"\0"), sector)
        # The ready marker must come only from the post-handoff read.
        self.assertNotIn(b"DISKORA_SAN_READY", sector)
        self.assertTrue(all(b == 0 for b in sector[446:510]), "partition table area must be empty")

    def test_disk_address_packet_reads_lba1_to_buffer(self):
        sector = mkscratch.boot_sector()
        i = sector.index(struct.pack("<BBH", 16, 0, 1))
        size, _, count, offset, segment, lba = struct.unpack_from("<BBHHHQ", sector, i)
        self.assertEqual((size, count, offset, segment, lba), (16, 1, mkscratch.BUFFER, 0, 1))
        # mov si, <dap address> precedes "mov ah,0x42; int 0x13".
        call = sector.index(b"\xb4\x42\xcd\x13")
        self.assertEqual(sector[call - 3], 0xBE)
        self.assertEqual(struct.unpack_from("<H", sector, call - 2)[0], mkscratch.ORG + i)

    def test_image_puts_marker_in_lba1(self):
        image = mkscratch.legacy_image(1)
        self.assertEqual(len(image), 1024 * 1024)
        self.assertTrue(image[512:].startswith(mkscratch.READY))


if __name__ == "__main__":
    unittest.main()
