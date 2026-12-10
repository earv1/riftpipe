#!/usr/bin/env python3
"""deploy/ci/netlog.py <out file> — list this network namespace's off-machine TCP connections (docs/ci.md → Hermetic network).

Every 0.5 s it reads /proc/net/tcp and /proc/net/tcp6. A connection is one (local port, remote address, remote port)
whose remote address is neither loopback nor unspecified (listening sockets have none); TIME_WAIT entries count too,
so a connection that closed within the interval is usually still seen. On SIGTERM or SIGINT it writes <out file>: one
line per remote address, "<connections>\t<ip>:<port>", most first, then "total\t<connections>", and exits.
"""
import ipaddress
import signal
import sys
import time

seen = set()


def remote(hexaddr):
    ip_hex, port_hex = hexaddr.split(":")
    raw = bytes.fromhex(ip_hex)
    # /proc stores each 32-bit word in host (little-endian) order.
    raw = b"".join(raw[i:i + 4][::-1] for i in range(0, len(raw), 4))
    ip = ipaddress.ip_address(raw)
    if ip.version == 6 and ip.ipv4_mapped:
        ip = ip.ipv4_mapped
    return ip, int(port_hex, 16)


def sample():
    for path in ("/proc/net/tcp", "/proc/net/tcp6"):
        try:
            with open(path) as f:
                next(f)
                for line in f:
                    cols = line.split()
                    ip, port = remote(cols[2])
                    if ip.is_loopback or ip.is_unspecified:
                        continue
                    seen.add((int(cols[1].split(":")[1], 16), str(ip), port))
        except FileNotFoundError:
            pass


def finish(*_):
    counts = {}
    for _, ip, port in seen:
        key = f"[{ip}]:{port}" if ":" in ip else f"{ip}:{port}"
        counts[key] = counts.get(key, 0) + 1
    with open(sys.argv[1], "w") as out:
        for key, n in sorted(counts.items(), key=lambda kv: (-kv[1], kv[0])):
            out.write(f"{n}\t{key}\n")
        out.write(f"total\t{len(seen)}\n")
    sys.exit(0)


signal.signal(signal.SIGTERM, finish)
signal.signal(signal.SIGINT, finish)
while True:
    sample()
    time.sleep(0.5)
