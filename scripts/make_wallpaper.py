"""Generate MikroOS's default wallpaper: an original abstract "aurora" image.

Writes a 24-bit uncompressed BMP (the format the compositor embeds).
Usage: python3 -I make_wallpaper.py OUT.bmp [WIDTH HEIGHT]
"""
import struct
import sys

import numpy as np

out = sys.argv[1]
W = int(sys.argv[2]) if len(sys.argv) > 2 else 1024
H = int(sys.argv[3]) if len(sys.argv) > 3 else 768

y, x = np.mgrid[0:H, 0:W].astype(np.float64)
u, v = x / W, y / H

# Deep navy base with a gentle vertical lift.
img = np.zeros((H, W, 3))
img[...] = np.array([0.035, 0.045, 0.11])
img += (1 - v)[..., None] * np.array([0.02, 0.025, 0.06])


def glow(cx, cy, rx, ry, color, strength):
    d = ((u - cx) / rx) ** 2 + ((v - cy) / ry) ** 2
    return np.exp(-d)[..., None] * np.array(color) * strength


# Soft colour fields (violet = the OS accent #6E56E8, teal, magenta, blue).
img += glow(0.18, 0.28, 0.42, 0.38, [0.43, 0.34, 0.91], 0.55)
img += glow(0.82, 0.22, 0.35, 0.30, [0.10, 0.65, 0.80], 0.40)
img += glow(0.70, 0.86, 0.45, 0.30, [0.85, 0.30, 0.65], 0.38)
img += glow(0.40, 0.70, 0.30, 0.25, [0.25, 0.35, 0.95], 0.30)

# Flowing aurora ribbons: thin bright bands along sine curves.
for k, (amp, freq, phase, y0, col, s) in enumerate([
    (0.09, 1.6, 0.3, 0.52, [0.55, 0.80, 1.00], 0.22),
    (0.07, 2.1, 1.9, 0.60, [0.75, 0.55, 1.00], 0.18),
    (0.05, 2.7, 3.7, 0.67, [1.00, 0.60, 0.85], 0.12),
]):
    curve = y0 + amp * np.sin(2 * np.pi * (freq * u + phase / (2 * np.pi))) + 0.03 * np.sin(9 * u + k)
    dist = v - curve
    band = np.exp(-(dist / 0.018) ** 2) + 0.35 * np.exp(-(dist / 0.07) ** 2)
    # Fade the ribbons toward the edges of the screen.
    fade = np.sin(np.pi * np.clip(u * 1.05 - 0.02, 0, 1)) ** 1.5
    img += (band * fade)[..., None] * np.array(col) * s

# Vignette to keep the desktop edges calm.
vig = 1 - 0.35 * (((u - 0.5) / 0.75) ** 2 + ((v - 0.5) / 0.75) ** 2)
img *= np.clip(vig, 0.55, 1)[..., None]

# Gentle tone mapping + ordered noise dither (no banding in 8 bits).
img = 1 - np.exp(-img * 1.6)
rng = np.random.default_rng(7)
img = np.clip(img * 255 + rng.uniform(-0.6, 0.6, img.shape), 0, 255).astype(np.uint8)

# BMP: bottom-up rows, BGR, rows already 4-byte aligned for W*3 % 4 == 0.
assert (W * 3) % 4 == 0
pixels = img[::-1, :, ::-1].tobytes()
header = struct.pack('<2sIHHI', b'BM', 54 + len(pixels), 0, 0, 54)
info = struct.pack('<IiiHHIIiiII', 40, W, H, 1, 24, 0, len(pixels), 2835, 2835, 0, 0)
with open(out, 'wb') as f:
    f.write(header + info + pixels)
print(out, W, H)
