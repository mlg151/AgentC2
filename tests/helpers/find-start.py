"""Print the centre of the Start button beside a focused input.

The label is too small for OCR to segment reliably, and the button sits just to
the right of the input's focus ring, so the ring and the button fill locate it.
"""
import sys

from PIL import Image

image = Image.open(sys.argv[1]).convert("RGB")
width, height = image.size
ring = None
for y in range(90, min(240, height)):
    xs = [
        x
        for x in range(0, min(700, width))
        if (lambda p: p[0] > 100 and p[0] - p[2] > 50)(image.getpixel((x, y)))
    ]
    if len(xs) > 100:
        ring = (xs[-1], y)
        break
if ring is None:
    raise SystemExit(1)
right, y = ring
button = right + 12
for x in range(right + 4, min(right + 120, width)):
    red, green, blue = image.getpixel((x, y + 18))
    if abs(red - green) < 14 and abs(green - blue) < 14 and 45 < red < 100:
        button = x + 20
        break
print(button, y + 18)
