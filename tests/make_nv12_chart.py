"""Generate and independently verify the two-patch SMPTE170M H.264 sample."""
import itertools
import subprocess
import sys
from pathlib import Path

import numpy as np

width, height = 1280, 720
patches = ((92, 156, 192), (128, 90, 80))
frame = b""
for plane in range(3):
    w, h = (width, height) if plane == 0 else (width // 2, height // 2)
    row = b"".join(bytes([color[plane]]) * (w // 2) for color in patches)
    frame += row * h
out = Path(sys.argv[1])
launch = ["gst-launch-1.0", "-q"]
pipeline = (
    f"fdsrc fd=0 ! rawvideoparse format=i420 width={width} height={height} framerate=24/1 ! "
    "video/x-raw,colorimetry=bt601 ! x264enc pass=quant quantizer=1 key-int-max=1 "
    "speed-preset=ultrafast ! h264parse ! mp4mux ! filesink"
)
subprocess.run([*launch, *pipeline.split(), f"location={out}"], input=frame * 24, check=True)
# Check every coded sample using a decoder independent of the V4L2 driver.
pipeline = "! qtdemux ! h264parse ! avdec_h264 ! video/x-raw,format=I420 ! fdsink fd=1"
decoded = subprocess.check_output([*launch, "filesrc", f"location={out}", *pipeline.split()])
if decoded != frame * 24:
    raise ValueError("H.264 software decode differs from the input chart")


# Derive the sRGB readback bounds from SMPTE-C / BT.709 chromaticities (D65),
# BT.601 limited-range YCbCr and the SMPTE170M inverse transfer function.
# Enumerate half a code either way around each 8-bit YCbCr input and around
# each reconstructed R'G'B' component, then round the sRGB store to 8 bits.
def rgb_to_xyz(chromaticities):
    columns = np.array([[x / y, 1.0, (1 - x - y) / y] for x, y in chromaticities]).T
    wx, wy = 0.31271, 0.32902
    return columns @ np.diag(
        np.linalg.solve(columns, (wx / wy, 1.0, (1 - wx - wy) / wy))
    )


source = rgb_to_xyz(((0.630, 0.340), (0.310, 0.595), (0.155, 0.070)))
target = rgb_to_xyz(((0.640, 0.330), (0.300, 0.600), (0.150, 0.060)))
gamut = np.linalg.solve(target, source)
for patch in patches:
    encoded = []
    for offsets in itertools.product((-0.5, 0.5), repeat=6):
        y, u, v = (np.array(patch) + offsets[:3] - [16, 128, 128]) / [219, 224, 224]
        r, b = y + 1.402 * v, y + 1.772 * u
        g = (y - 0.299 * r - 0.114 * b) / 0.587
        rgb = np.array([r, g, b]) + np.array(offsets[3:]) / 255
        linear = gamut @ np.where(
            rgb < 0.081, rgb / 4.5, ((rgb + 0.099) / 1.099) ** (1 / 0.45)
        )
        srgb = np.where(
            linear <= 0.0031308, linear * 12.92, 1.055 * linear ** (1 / 2.4) - 0.055
        )
        encoded.append(np.rint(srgb * 255).astype(int))
    print(patch, "RGB min", np.min(encoded, axis=0), "RGB max", np.max(encoded, axis=0))
