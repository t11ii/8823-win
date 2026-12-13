# Pack the rendered icons into a macOS .icns.
import shutil
import struct
import subprocess
import sys
from pathlib import Path


def small_icon(png, size):
    # macOS decodes the 16 and 32 pt 1x entries as planar ARGB. Putting a
    # PNG there produces noise when iconutil reads the small icons back.
    rgba = subprocess.check_output([
        shutil.which("magick") or "convert", str(png), "-depth", "8", "rgba:-"
    ])
    if len(rgba) != size * size * 4:
        raise ValueError(f"Unexpected raster size for {png}")

    # ICNS run-length encoding permits literal runs of up to 128 bytes.
    data = bytearray(b"ARGB")
    for channel in (3, 0, 1, 2):
        plane = rgba[channel::4]
        for offset in range(0, len(plane), 128):
            block = plane[offset:offset + 128]
            data.append(len(block) - 1)
            data.extend(block)
    return data


src, out = sys.argv[1:3]
ents = [('ic04', 16), ('ic05', 32), ('ic07', 128), ('ic08', 256), ('ic09', 512), ('ic10', 1024),
        ('ic11', 32), ('ic12', 64), ('ic13', 256), ('ic14', 512)]
body = b''
for t, n in ents:
    png = Path(src) / f'm{n}.png'
    d = small_icon(png, n) if t in ('ic04', 'ic05') else png.read_bytes()
    body += t.encode() + struct.pack('>I', len(d) + 8) + d
Path(out).write_bytes(b'icns' + struct.pack('>I', len(body) + 8) + body)
