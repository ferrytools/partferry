#!/usr/bin/env python3
"""Erzeugt das Partferry-Logo (Programmsymbol, PNGs für App, Installer und README).

Eigene, einfache Grafik im Stil der ferrytools: Fähre über einer Welle, der Rumpf
ist in drei Partitionen geteilt. Keine fremden Marken.
Aufruf: python3 tools/make-icons.py   (benötigt Pillow)
"""
import math
from pathlib import Path
from PIL import Image, ImageDraw

ROOT = Path(__file__).resolve().parent.parent
ASSETS = ROOT / "app" / "Partferry.App" / "Assets"
COLOR = (13, 148, 136)  # Petrol: Partferry (Tunnelferry ist blau)
SIZES = [16, 20, 24, 32, 40, 48, 64, 128, 256]
S = 512  # Arbeitsgröße, danach verkleinert (Kantenglättung)


def draw():
    im = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    d = ImageDraw.Draw(im)
    d.rounded_rectangle([16, 16, S - 16, S - 16], radius=110, fill=COLOR + (255,))
    white = (255, 255, 255, 255)
    # Rumpf der Fähre
    d.polygon([(96, 270), (416, 270), (370, 350), (142, 350)], fill=white)
    # Rumpf in drei "Partitionen" teilen (Fugen in Hintergrundfarbe)
    for x in (156, 296):  # ungleich große Partitionen wie im Partitionsbalken
        d.rectangle([x - 9, 262, x + 9, 358], fill=COLOR + (255,))
    # Aufbau
    d.rectangle([170, 200, 330, 262], fill=white)
    d.rectangle([200, 150, 260, 200], fill=white)
    # Welle
    pts = [(x, 392 + 18 * math.sin((x - 80) / 352 * 4 * math.pi)) for x in range(80, 433, 4)]
    d.line(pts, fill=white, width=30, joint="curve")
    return im


def main():
    ASSETS.mkdir(parents=True, exist_ok=True)
    big = draw()
    imgs = [big.resize((n, n), Image.LANCZOS) for n in SIZES]
    imgs[-1].save(ASSETS / "partferry.ico", format="ICO", sizes=[(n, n) for n in SIZES],
                  append_images=imgs[:-1], bitmap_format="png")
    big.resize((256, 256), Image.LANCZOS).save(ASSETS / "partferry-256.png")
    big.resize((64, 64), Image.LANCZOS).save(ASSETS / "partferry-64.png")
    # Installer: kleines Bild oben rechts im Assistenten (55 x 55 bzw. 2x), BMP auf Weiß
    for n in (55, 110):
        small = big.resize((n, n), Image.LANCZOS)
        flat = Image.new("RGB", (n, n), (255, 255, 255))
        flat.paste(small, (0, 0), small)
        flat.save(ROOT / "installer" / f"wizard-small-{n}.bmp")
    for f in sorted(ASSETS.iterdir()):
        print(f.relative_to(ROOT))


if __name__ == "__main__":
    main()
