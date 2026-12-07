"""Genera assets/icon.png (256x256) y assets/icon.ico (multi-tamano).

Uso: python assets/make_icon.py   (requiere Pillow)
Dibuja a 1024 px y reduce con LANCZOS para obtener antialias.
Tamanos <= 32 usan una version simplificada (play + corchetes).
"""
from pathlib import Path
from PIL import Image, ImageDraw

S = 1024
OUT = Path(__file__).resolve().parent
BG1, BG2 = (0x1B, 0x15, 0x30), (0x2D, 0x1B, 0x4E)
CYAN, PINK, WHITE = (0x22, 0xD3, 0xEE), (0xF4, 0x72, 0xB6), (255, 255, 255)


def render(simple: bool) -> Image.Image:
    # fondo degradado diagonal
    grad = Image.new("RGB", (S, S))
    px = grad.load()
    for y in range(S):
        for x in range(S):
            t = (x + y) / (2 * (S - 1))
            px[x, y] = tuple(round(a + (b - a) * t) for a, b in zip(BG1, BG2))
    mask = Image.new("L", (S, S), 0)
    ImageDraw.Draw(mask).rounded_rectangle((0, 0, S - 1, S - 1), radius=int(S * 0.22), fill=255)
    img = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    img.paste(grad, (0, 0), mask)
    d = ImageDraw.Draw(img)

    # corchetes de recorte en las esquinas
    m = int(S * 0.15)
    L = int(S * (0.26 if simple else 0.22))
    w = int(S * (0.10 if simple else 0.065))
    lo, hi = m, S - m
    for cx, cy, sx, sy in ((lo, lo, 1, 1), (hi, lo, -1, 1), (lo, hi, 1, -1), (hi, hi, -1, -1)):
        d.rectangle((min(cx - w // 2 * sx, cx + L * sx), min(cy - w // 2 * sy, cy + w // 2 * sy),
                     max(cx - w // 2 * sx, cx + L * sx), max(cy - w // 2 * sy, cy + w // 2 * sy)), fill=CYAN)
        d.rectangle((min(cx - w // 2 * sx, cx + w // 2 * sx), min(cy - w // 2 * sy, cy + L * sy),
                     max(cx - w // 2 * sx, cx + w // 2 * sx), max(cy - w // 2 * sy, cy + L * sy)), fill=CYAN)

    # triangulo play
    cy = S * (0.5 if simple else 0.38)
    h = S * (0.40 if simple else 0.28)
    wd = h * 0.87
    x0 = S * 0.5 - wd * 0.36
    d.polygon([(x0, cy - h / 2), (x0, cy + h / 2), (x0 + wd, cy)], fill=WHITE)

    if not simple:
        # forma de onda con pico destacado
        base = S * 0.69
        heights = [0.05, 0.09, 0.06, 0.12, 0.07, 0.10, 0.05]
        n = len(heights)
        bw, gap = S * 0.05, S * 0.025
        total = n * bw + (n - 1) * gap
        x = (S - total) / 2
        for i, hh in enumerate(heights):
            peak = i == 3
            hp = S * hh
            col = PINK if peak else CYAN
            d.rounded_rectangle((x, base - hp, x + bw, base + hp), radius=bw / 2, fill=col)
            x += bw + gap
    return img


def main() -> None:
    full, simple = render(False), render(True)
    full.resize((256, 256), Image.LANCZOS).save(OUT / "icon.png")
    sizes = [16, 24, 32, 48, 64, 128, 256]
    # ICO escrito a mano (entradas PNG) para conservar la variante simple en tamanos pequenos
    import io, struct
    blobs = []
    for sz in sizes:
        buf = io.BytesIO()
        (simple if sz <= 32 else full).resize((sz, sz), Image.LANCZOS).save(buf, format="PNG")
        blobs.append(buf.getvalue())
    out = struct.pack("<HHH", 0, 1, len(sizes))
    off = 6 + 16 * len(sizes)
    for sz, b in zip(sizes, blobs):
        out += struct.pack("<BBBBHHII", sz % 256, sz % 256, 0, 0, 1, 32, len(b), off)
        off += len(b)
    (OUT / "icon.ico").write_bytes(out + b"".join(blobs))
    print("ok:", OUT / "icon.png", OUT / "icon.ico")


if __name__ == "__main__":
    main()
