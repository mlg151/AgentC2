"""Print the centre of a focused input in a preview screenshot.

The create form's only text is the path the user typed, which OCR drops, so the
field is located by the brighter outline drawn around a focused input.
"""
import sys

from PIL import Image

image = Image.open(sys.argv[1]).convert("RGB")
for y in range(100, min(260, image.size[1])):
    for x in range(0, min(400, image.size[0])):
        red, green, blue = image.getpixel((x, y))
        if red > 120 and 60 < green < 140 and blue < 90 and red - blue > 60:
            print(x + 30, y)
            raise SystemExit(0)
raise SystemExit(1)
