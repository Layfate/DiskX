#!/usr/bin/env python3
"""Scratch disk images for the iSCSI sanboot rehearsal (tests/iscsi/rehearse.sh).

  mkscratch.py legacy OUT [--size-mib N]

Writes a raw disk whose MBR boot sector, once firmware (iPXE's INT 13h SAN
hook) hands over to it:

  1. prints  DISKORA_SAN_HANDOFF  on COM1 (port 0x3f8, for VMs) and on the
     screen (INT 10h teletype, for physical clients);
  2. reads LBA 1 from the boot drive with INT 13h AH=42h (extended read);
  3. prints the NUL-terminated text stored there, DISKORA_SAN_READY, the
     same way.

The ready marker is only in sector 1, so seeing it on the serial console
proves a block read over iSCSI succeeded after the firmware handoff.
On a read error the sector prints DISKORA_SAN_READ_FAILED instead.

The UEFI image (GPT + ESP with GRUB) is built by rehearse.sh with standard
tools; see build_uefi_image there.
"""

import argparse
import struct
import sys

HANDOFF = b"DISKORA_SAN_HANDOFF\r\n\0"
READY = b"DISKORA_SAN_READY\r\n\0"
FAILED = b"DISKORA_SAN_READ_FAILED\r\n\0"
ORG = 0x7C00
BUFFER = 0x8000


class Asm:
    """Just enough of a 16-bit assembler: bytes plus label fixups."""

    def __init__(self):
        self.code = bytearray()
        self.labels = {}
        self.fixups = []  # (offset, label, kind)

    def emit(self, *parts):
        for part in parts:
            self.code += bytes(part) if isinstance(part, (bytes, bytearray, list)) else bytes([part])

    def label(self, name):
        self.labels[name] = len(self.code)

    def abs16(self, name):  # absolute address of a label
        self.fixups.append((len(self.code), name, "abs16"))
        self.code += b"\0\0"

    def rel8(self, name):
        self.fixups.append((len(self.code), name, "rel8"))
        self.code += b"\0"

    def rel16(self, name):
        self.fixups.append((len(self.code), name, "rel16"))
        self.code += b"\0\0"

    def link(self):
        for off, name, kind in self.fixups:
            target = self.labels[name]
            if kind == "abs16":
                struct.pack_into("<H", self.code, off, ORG + target)
            elif kind == "rel8":
                rel = target - (off + 1)
                if not -128 <= rel <= 127:
                    raise ValueError(f"short jump to {name} out of range")
                struct.pack_into("<b", self.code, off, rel)
            else:
                struct.pack_into("<h", self.code, off, target - (off + 2))
        return bytes(self.code)


def boot_sector():
    a = Asm()
    a.emit(0xFA)                                # cli
    a.emit(0xFC)                                # cld
    a.emit(0x31, 0xC0)                          # xor ax, ax
    a.emit(0x8E, 0xD8)                          # mov ds, ax
    a.emit(0x8E, 0xC0)                          # mov es, ax
    a.emit(0x8E, 0xD0)                          # mov ss, ax
    a.emit(0xBC), a.emit(struct.pack("<H", ORG))  # mov sp, 0x7c00
    a.emit(0xFB)                                # sti
    a.emit(0x88, 0x16), a.abs16("drive")        # mov [drive], dl   (BIOS boot drive)
    a.emit(0xBE), a.abs16("handoff")            # mov si, handoff
    a.emit(0xE8), a.rel16("print")              # call print
    a.emit(0x8A, 0x16), a.abs16("drive")        # mov dl, [drive]
    a.emit(0xBE), a.abs16("dap")                # mov si, dap
    a.emit(0xB4, 0x42)                          # mov ah, 0x42
    a.emit(0xCD, 0x13)                          # int 0x13
    a.emit(0x72), a.rel8("fail")                # jc fail
    a.emit(0xBE), a.emit(struct.pack("<H", BUFFER))  # mov si, BUFFER
    a.emit(0xE8), a.rel16("print")              # call print
    a.label("halt")
    a.emit(0xF4)                                # hlt
    a.emit(0xEB), a.rel8("halt")                # jmp halt
    a.label("fail")
    a.emit(0xBE), a.abs16("failed")             # mov si, failed
    a.emit(0xE8), a.rel16("print")              # call print
    a.emit(0xEB), a.rel8("halt")                # jmp halt
    a.label("print")                            # print NUL-terminated DS:SI to COM1 and screen
    a.label("print_loop")
    a.emit(0xAC)                                # lodsb
    a.emit(0x84, 0xC0)                          # test al, al
    a.emit(0x74), a.rel8("print_done")          # jz print_done
    a.emit(0xBA, 0xF8, 0x03)                    # mov dx, 0x3f8
    a.emit(0xEE)                                # out dx, al          (serial: VMs)
    a.emit(0xB4, 0x0E)                          # mov ah, 0x0e
    a.emit(0xBB, 0x07, 0x00)                    # mov bx, 0x0007
    a.emit(0xCD, 0x10)                          # int 0x10            (screen: physical)
    a.emit(0xEB), a.rel8("print_loop")          # jmp print_loop
    a.label("print_done")
    a.emit(0xC3)                                # ret
    a.label("drive")
    a.emit(0x00)
    a.label("dap")                              # INT 13h extensions disk address packet
    a.emit(struct.pack("<BBHHHQ", 16, 0, 1, BUFFER, 0, 1))  # 1 sector, 0000:8000, LBA 1
    a.label("handoff")
    a.emit(HANDOFF)
    a.label("failed")
    a.emit(FAILED)
    code = a.link()
    if len(code) > 446:  # keep clear of the partition table
        raise ValueError(f"boot code is {len(code)} bytes")
    return code.ljust(510, b"\0") + b"\x55\xaa"


def legacy_image(size_mib):
    image = bytearray(size_mib * 1024 * 1024)
    image[0:512] = boot_sector()
    image[512:512 + len(READY)] = READY
    return bytes(image)


def main(argv=None):
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = p.add_subparsers(dest="kind", required=True)
    leg = sub.add_parser("legacy")
    leg.add_argument("out")
    leg.add_argument("--size-mib", type=int, default=16)
    args = p.parse_args(argv)
    with open(args.out, "wb") as f:
        f.write(legacy_image(args.size_mib))
    print(f"wrote {args.out}", file=sys.stderr)


if __name__ == "__main__":
    main()
