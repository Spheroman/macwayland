"""Copy rootful Xwayland, its display modes at HZ instead of 60.

    python3 -I xwayland-hz.py XWAYLAND HZ OUT

Rootful Xwayland (-geometry, -fullscreen) makes up its RandR modes in
xwl_randr_add_modes_fixed (hw/xwayland/xwayland-output.c) at a fixed 60 Hz,
whatever the compositor says, and games cap their frame rate there
(Deadlock: at 60 on a 120 Hz screen). The 60.0f is two `mov w0,
#0x42700000` in that function (aarch64; nixpkgs' 24.1), the only ones in
the binary; each becomes HZ as a float. The refresh only describes the
modes: Xwayland presents by the compositor's frame callbacks either way.
Refuses a binary without exactly those two instructions.
"""

import struct
import sys


def movz_w0_high(value: int) -> bytes:
    """`movz w0, #value, lsl #16`: w0 = value << 16."""
    return struct.pack("<I", 0x52A00000 | (value << 5))


def main() -> int:
    src, hz, out = sys.argv[1], int(sys.argv[2]), sys.argv[3]
    bits = struct.unpack("<I", struct.pack("<f", float(hz)))[0]
    if not 1 <= hz <= 1000 or bits & 0xFFFF:
        print(f"xwayland-hz: {hz} Hz isn't a float one instruction can load", file=sys.stderr)
        return 1
    data = bytearray(open(src, "rb").read())
    sixty = movz_w0_high(0x4270)  # 60.0f = 0x42700000
    found = [i for i in range(0, len(data) - 3, 4) if data[i : i + 4] == sixty]
    if len(found) != 2 or found[1] - found[0] > 0x150:
        print(f"xwayland-hz: {src} isn't the Xwayland this knows ({len(found)} loads of 60.0f)", file=sys.stderr)
        return 1
    for i in found:
        data[i : i + 4] = movz_w0_high(bits >> 16)
    with open(out, "wb") as f:
        f.write(data)
    return 0


if __name__ == "__main__":
    sys.exit(main())
