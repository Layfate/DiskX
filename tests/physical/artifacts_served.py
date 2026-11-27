#!/usr/bin/env python3
"""Did a client fetch the diagnostic artifacts in full? (tests/physical/record.sh)

  artifacts_served.py PCAP_CHECK JOURNAL KERNEL INITRD

PCAP_CHECK is the output of `pcap_dhcp.py boot`; its first line is JSON with
the client's leases. JOURNAL holds diskora-server's `boot request` lines:

  ... boot request peer=192.168.50.123:49152 path=/boot/v1/artifacts/linux-diagnostic/kernel status=200 bytes=14454144

Prints `passed` when a leased address fetched both artifacts with status 200
and exactly the configured files' sizes, otherwise `failed` and the reason.
Exit status 0 / 1 accordingly.
"""

import json
import os
import re
import sys

KERNEL = "/boot/v1/artifacts/linux-diagnostic/kernel"
INITRD = "/boot/v1/artifacts/linux-diagnostic/initrd"
FIELD = re.compile(r"(\w+)=(\S+)")


def lease_ips(pcap_check_text):
    first = pcap_check_text.splitlines()[0] if pcap_check_text else ""
    try:
        return {ip for ip, _issuer in json.loads(first)["leases"]}
    except (ValueError, KeyError, TypeError):
        return set()


def served(journal_lines, ips, want):
    """Paths from `want` ({path: size}) fetched in full by one of `ips`."""
    seen = set()
    for line in journal_lines:
        if "boot request" not in line:
            continue
        fields = dict(FIELD.findall(line))
        peer = fields.get("peer", "").rsplit(":", 1)[0]
        path = fields.get("path")
        if (peer in ips and fields.get("status") == "200" and path in want
                and fields.get("bytes", "").isdigit() and int(fields["bytes"]) == want[path]):
            seen.add(path)
    return seen


def check(pcap_check_text, journal_lines, kernel_size, initrd_size):
    ips = lease_ips(pcap_check_text)
    if not ips:
        return False, "no client lease in the capture"
    want = {KERNEL: kernel_size, INITRD: initrd_size}
    missing = sorted(set(want) - served(journal_lines, ips, want))
    if missing:
        return False, f"not fetched in full by {sorted(ips)}: {', '.join(missing)}"
    return True, f"fetched in full by {sorted(ips)}"


def main(argv):
    if len(argv) != 4:
        print(__doc__, file=sys.stderr)
        return 2
    pcap_check, journal, kernel, initrd = argv
    with open(pcap_check, encoding="utf-8", errors="replace") as f:
        text = f.read()
    with open(journal, encoding="utf-8", errors="replace") as f:
        lines = f.readlines()
    ok, why = check(text, lines, os.path.getsize(kernel), os.path.getsize(initrd))
    print("passed" if ok else "failed", why)
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
