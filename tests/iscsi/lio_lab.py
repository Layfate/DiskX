#!/usr/bin/env python3
"""Disposable LIO iSCSI targets for Diskora lab experiments (Task 5).

Not the v0.2.0 storage helper: a lab tool for the Windows 11 iSCSI
feasibility run and its VM rehearsal. It only creates, inspects and removes
objects it names itself:

  target IQN   iqn.2026-11.invalid.diskora:lab-<name>
  backstore    diskora-lab-<name>

(".invalid" is a reserved TLD, so the IQN cannot collide with a real naming
authority.) Nothing is written to the saved LIO configuration, so a reboot
of the lab server drops the target.

  lio_lab.py create  NAME --portal IP[:PORT] --initiator IQN
                     (--file PATH --size SIZE | --block DEV --disposable)
                     [--chap-file FILE]
  lio_lab.py status  NAME            JSON: target, LUN, ACLs, sessions
  lio_lab.py sessions NAME           initiator IQNs logged in, one per line
  lio_lab.py ipxe    NAME --portal IP[:PORT] --initiator IQN [--chap-file FILE]
                     [--mode attach|sanboot]
                     prints an iPXE script for this target
  lio_lab.py destroy NAME            removes the target and backstore only
                                     (never the backing file or device)

--chap-file holds two lines: user name, then secret (12-16 characters; the
Windows initiator rejects other lengths). Keep it mode 0600. The secret is
never printed by `status`; `ipxe` embeds it because iPXE needs it in the
script, so serve that script only on the isolated lab segment.

Requires root, python3-rtslib-fb, and the target_core_mod, target_core_file /
target_core_iblock and iscsi_target_mod kernel modules.
"""

import argparse
import ipaddress
import json
import os
import re
import stat
import sys

IQN_PREFIX = "iqn.2026-11.invalid.diskora:lab-"
BACKSTORE_PREFIX = "diskora-lab-"
NAME_RE = re.compile(r"^[a-z0-9][a-z0-9-]{0,31}$")
IQN_RE = re.compile(r"^iqn\.\d{4}-\d{2}\.[a-z0-9.-]+(:[^\s]+)?$")
SIZE_RE = re.compile(r"^(\d+)([KMGT]?)$")


def fail(msg):
    print(f"lio_lab: {msg}", file=sys.stderr)
    sys.exit(1)


def rtslib():
    try:
        import rtslib_fb  # noqa: PLC0415 - only needed for target operations
    except ImportError:
        fail("python3-rtslib-fb is not installed")
    return rtslib_fb


def check_name(name):
    if not NAME_RE.match(name):
        fail(f"name {name!r}: use 1-32 lowercase letters, digits and '-'")
    return name


def check_iqn(iqn):
    if not IQN_RE.match(iqn):
        fail(f"{iqn!r} is not an iqn.YYYY-MM.<domain>[:<id>] name")
    return iqn


def parse_portal(text):
    host, _, port = text.partition(":")
    try:
        ip = ipaddress.IPv4Address(host)
    except ValueError:
        fail(f"portal {text!r}: expected IPv4[:port]")
    if ip.is_unspecified:
        fail("portal 0.0.0.0 would listen on every interface; name the lab address")
    if port and not port.isdigit():
        fail(f"portal {text!r}: port must be a number")
    port = int(port) if port else 3260
    if not 0 < port < 65536:
        fail(f"portal port {port} out of range")
    return str(ip), port


def parse_size(text):
    m = SIZE_RE.match(text.upper())
    if not m:
        fail(f"size {text!r}: expected e.g. 64M or 40G")
    return int(m.group(1)) * 1024 ** "BKMGT".index(m.group(2) or "B")


def read_chap(path):
    if path is None:
        return None
    st = os.stat(path)
    if os.name == "posix" and st.st_mode & (stat.S_IRWXG | stat.S_IRWXO):
        fail(f"{path} is readable by group or others; chmod 0600 it")
    with open(path, encoding="utf-8") as f:
        lines = [line.strip() for line in f.read().splitlines() if line.strip()]
    if len(lines) != 2:
        fail(f"{path}: expected two lines, user name then secret")
    user, secret = lines
    if not 12 <= len(secret) <= 16:
        fail(f"{path}: CHAP secret must be 12-16 characters")
    return user, secret


def target_iqn(name):
    return IQN_PREFIX + name


def backstore_name(name):
    return BACKSTORE_PREFIX + name


def find_target(rts, name):
    iscsi = rts.FabricModule("iscsi")
    for t in iscsi.targets:
        if t.wwn == target_iqn(name):
            return t
    return None


def find_backstore(rts, name):
    for so in rts.RTSRoot().storage_objects:
        if so.name == backstore_name(name):
            return so
    return None


def cmd_create(args):
    rts = rtslib()
    name = check_name(args.name)
    initiator = check_iqn(args.initiator)
    ip, port = parse_portal(args.portal)
    chap = read_chap(args.chap_file)
    if find_target(rts, name) or find_backstore(rts, name):
        fail(f"lab target {name} already exists; destroy it first")

    if args.block:
        if not args.disposable:
            fail("--block exposes a whole device to a client that will write to it; "
                 "pass --disposable to confirm it holds nothing you need")
        if not stat.S_ISBLK(os.stat(args.block).st_mode):
            fail(f"{args.block} is not a block device")
        with open("/proc/mounts", encoding="utf-8") as mounts:
            real = os.path.realpath(args.block)
            if any(os.path.realpath(line.split()[0]) == real for line in mounts):
                fail(f"{args.block} is mounted")
        so = rts.BlockStorageObject(backstore_name(name), dev=args.block)
    else:
        if not args.file or not args.size:
            fail("give --file PATH --size SIZE, or --block DEV --disposable")
        # write_back=False: the backing file is opened O_DSYNC, so a write the
        # initiator saw complete is on the server's storage.
        so = rts.FileIOStorageObject(backstore_name(name), dev=args.file,
                                     size=parse_size(args.size), write_back=False)

    try:
        target = rts.Target(rts.FabricModule("iscsi"), wwn=target_iqn(name))
        tpg = rts.TPG(target, 1)
        tpg.set_attribute("generate_node_acls", "0")  # explicit ACLs only
        tpg.set_attribute("demo_mode_write_protect", "1")
        tpg.set_attribute("authentication", "1" if chap else "0")
        rts.NetworkPortal(tpg, ip, port)
        lun = rts.LUN(tpg, 0, so)
        acl = rts.NodeACL(tpg, initiator)
        if chap:
            acl.chap_userid, acl.chap_password = chap
        rts.MappedLUN(acl, 0, lun)
        tpg.enable = True
    except Exception as err:  # leave nothing half-built behind
        cleanup(rts, name)
        fail(f"cannot create target: {err}")
    print(json.dumps(status(rts, name)))


def status(rts, name):
    target = find_target(rts, name)
    so = find_backstore(rts, name)
    out = {"name": name, "target": target_iqn(name), "exists": bool(target),
           "backstore": None, "portals": [], "acls": []}
    if so is not None:
        out["backstore"] = {"name": so.name, "plugin": so.plugin, "udev_path": so.udev_path,
                            "size": getattr(so, "size", None)}
    if target is None:
        return out
    for tpg in target.tpgs:
        out["enabled"] = tpg.enable
        out["authentication"] = tpg.get_attribute("authentication") == "1"
        out["portals"] += [f"{p.ip_address}:{p.port}" for p in tpg.network_portals]
        for acl in tpg.node_acls:
            session = acl.session
            out["acls"].append({
                "initiator": acl.node_wwn,
                "chap": bool(acl.chap_userid),
                "mapped_luns": [m.mapped_lun for m in acl.mapped_luns],
                "session": None if not session else {
                    "state": session.get("state"),
                    "connections": [
                        {"address": c.get("address"), "state": c.get("cstate")}
                        for c in session.get("connections", [])
                    ],
                },
            })
    return out


def cmd_status(args):
    print(json.dumps(status(rtslib(), check_name(args.name)), indent=2))


def cmd_sessions(args):
    for acl in status(rtslib(), check_name(args.name))["acls"]:
        s = acl["session"]
        if s and s["state"] == "LOGGED_IN":
            print(acl["initiator"])


def cleanup(rts, name):
    target = find_target(rts, name)
    if target is not None:
        target.delete()
    so = find_backstore(rts, name)
    if so is not None:
        so.delete()


def cmd_destroy(args):
    rts = rtslib()
    name = check_name(args.name)
    cleanup(rts, name)
    print(f"removed {target_iqn(name)} and {backstore_name(name)} (backing storage kept)")


def ipxe_script(name, portal, initiator, chap, mode):
    ip, port = portal
    uri = f"iscsi:{ip}::{'' if port == 3260 else port}::{target_iqn(name)}"
    lines = [
        "#!ipxe",
        f"# Diskora lab iSCSI {mode} script for {target_iqn(name)}",
        "dhcp || goto failed",
        f"set initiator-iqn {initiator}",
    ]
    if chap:
        lines += [f"set username {chap[0]}", f"set password {chap[1]}"]
    if mode == "attach":
        # Attach, describe via iBFT, then hand over to the next boot device
        # (e.g. Windows Setup media) with the disk still registered as 0x80.
        lines += [
            f"echo Diskora lab: attaching {uri}",
            f"sanhook --drive 0x80 {uri} || goto failed",
            "echo Diskora lab: attached as drive 0x80; exiting to the next boot device",
            "set keep-san 1",
            "exit",
        ]
    else:
        lines += [
            f"echo Diskora lab: sanboot {uri}",
            f"sanboot --keep {uri} || goto failed",
        ]
    lines += [
        ":failed",
        "echo Diskora lab: iSCSI step failed",
        "shell",
    ]
    return "\n".join(lines) + "\n"


def cmd_ipxe(args):
    name = check_name(args.name)
    print(ipxe_script(name, parse_portal(args.portal), check_iqn(args.initiator),
                      read_chap(args.chap_file), args.mode), end="")


def main(argv=None):
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = p.add_subparsers(dest="cmd", required=True)

    c = sub.add_parser("create")
    c.add_argument("name")
    c.add_argument("--portal", required=True)
    c.add_argument("--initiator", required=True)
    c.add_argument("--file")
    c.add_argument("--size")
    c.add_argument("--block")
    c.add_argument("--disposable", action="store_true")
    c.add_argument("--chap-file")
    c.set_defaults(func=cmd_create)

    for cmd, func in (("status", cmd_status), ("sessions", cmd_sessions), ("destroy", cmd_destroy)):
        s = sub.add_parser(cmd)
        s.add_argument("name")
        s.set_defaults(func=func)

    i = sub.add_parser("ipxe")
    i.add_argument("name")
    i.add_argument("--portal", required=True)
    i.add_argument("--initiator", required=True)
    i.add_argument("--chap-file")
    i.add_argument("--mode", choices=("attach", "sanboot"), default="sanboot")
    i.set_defaults(func=cmd_ipxe)

    args = p.parse_args(argv)
    args.func(args)


if __name__ == "__main__":
    main()
