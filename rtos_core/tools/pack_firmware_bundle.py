#!/usr/bin/env python3
"""
Packs mujina-minerd, the harness and/or rtos_core.elf into one file for
POST /api/v0/firmware/bundle -- applies them in a single reboot instead
of uploading each separately (which reboots once per upload).

Format (see parse_firmware_bundle in mujina-miner/src/api/v0.rs):
    8 bytes   magic "MJBUNDL1" (minerd + harness) or "MJBUNDL2" (+ rtos_core)
    then for each section in order -- mujina-minerd, harness, [rtos_core]:
    4 bytes   section length, little-endian (0 = omitted)
    N bytes   the binary (if length > 0)

MJBUNDL2 is only written when --rtos-core is given, so a minerd/harness-only
bundle still installs on devices whose firmware predates rtos_core support.

Usage:
    python pack_firmware_bundle.py --out bundle.bin \
        --mujina-minerd ../../target/riscv64gc-unknown-linux-gnu/release/mujina-minerd.stripped \
        --harness mujina_test_harness \
        --rtos-core ../build/rtos_core.elf

Any of the three may be omitted (but not all).

Then upload it from the dashboard's Firmware page, or:
    curl -X POST --data-binary @bundle.bin \
        -H "Content-Type: application/octet-stream" \
        http://<device>/api/v0/firmware/bundle

The device keeps each replaced binary as <path>.prev and rolls back to it
automatically if the miner doesn't come up healthy after the reboot (see
deploy/update_guard.sh).
"""
import argparse
import struct
import sys


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", required=True, help="Output bundle file path")
    ap.add_argument("--mujina-minerd", metavar="PATH", help="Path to the mujina-minerd binary to include")
    ap.add_argument("--harness", metavar="PATH", help="Path to the mujina_test_harness binary to include")
    ap.add_argument("--rtos-core", metavar="PATH", help="Path to rtos_core.elf (big core) to include")
    args = ap.parse_args()

    if not (args.mujina_minerd or args.harness or args.rtos_core):
        print("error: need at least one of --mujina-minerd / --harness / --rtos-core", file=sys.stderr)
        sys.exit(1)

    def read_or_empty(path):
        if not path:
            return b""
        with open(path, "rb") as f:
            return f.read()

    sections = [
        ("mujina-minerd", read_or_empty(args.mujina_minerd)),
        ("harness", read_or_empty(args.harness)),
    ]
    magic = b"MJBUNDL1"
    if args.rtos_core:
        sections.append(("rtos_core", read_or_empty(args.rtos_core)))
        magic = b"MJBUNDL2"

    total = len(magic)
    with open(args.out, "wb") as f:
        f.write(magic)
        for _, data in sections:
            f.write(struct.pack("<I", len(data)))
            f.write(data)
            total += 4 + len(data)

    print(f"Wrote {args.out} ({total} bytes, {magic.decode()})")
    for name, data in sections:
        if data:
            print(f"  {name}: {len(data)} bytes")


if __name__ == "__main__":
    main()
