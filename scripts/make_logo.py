"""Generate the AI Island logo: two island blobs, the front one overlapping half of the back one.

Outputs (run from repo root):  python scripts/make_logo.py
  assets/logo.svg                         vector logo for the README
  assets/logo.png                         512 px raster
  apps/desktop/src-tauri/icons/icon.png   512 px app icon
  apps/desktop/src-tauri/icons/icon.ico   16-256 px Windows icon

The blob geometry is the island's own `.blob` (26x22, border-radius 50% 50% 45% 45%,
3x5 eyes at top 36%, 27% from each side).
"""
from pathlib import Path

import numpy as np
from PIL import Image

BACK = "#7FA7E0"   # codex blue
FRONT = "#E8906B"  # claude orange
EYE = "#111111"

W, H = 26.0, 22.0
S = 1.7                      # blob scale inside the logo
BW, BH = W * S, H * S
BACK_XY = (6.0, 2.0)
FRONT_XY = (6.0 + BW / 2, 6.0)  # half a blob to the right, a little lower
GAP = 1.6                    # transparent seam around the front blob
VIEW_W, VIEW_H = 6.0 + BW * 1.5 + 6.0, 6.0 + BH + 4.0


def blob_path(x0, y0):
    rx_t, ry_t = W / 2 * S, H / 2 * S
    rx_b, ry_b = W * 0.45 * S, H * 0.45 * S
    return (
        f"M{x0:.2f},{y0 + ry_t:.2f} "
        f"A{rx_t:.2f},{ry_t:.2f} 0 0 1 {x0 + BW / 2:.2f},{y0:.2f} "
        f"A{rx_t:.2f},{ry_t:.2f} 0 0 1 {x0 + BW:.2f},{y0 + ry_t:.2f} "
        f"L{x0 + BW:.2f},{y0 + BH - ry_b:.2f} "
        f"A{rx_b:.2f},{ry_b:.2f} 0 0 1 {x0 + BW - rx_b:.2f},{y0 + BH:.2f} "
        f"L{x0 + rx_b:.2f},{y0 + BH:.2f} "
        f"A{rx_b:.2f},{ry_b:.2f} 0 0 1 {x0:.2f},{y0 + BH - ry_b:.2f} Z"
    )


def eyes(x0, y0):
    ew, eh = 3 * S, 5 * S
    ey = y0 + 0.36 * BH
    return [(x0 + 0.27 * BW, ey, ew, eh), (x0 + BW - 0.27 * BW - ew, ey, ew, eh)]


def svg():
    eye_rects = lambda xy: "".join(
        f'<rect x="{x:.2f}" y="{y:.2f}" width="{w:.2f}" height="{h:.2f}" rx="{w / 2:.2f}" fill="{EYE}"/>'
        for x, y, w, h in eyes(*xy)
    )
    front = blob_path(*FRONT_XY)
    return f"""<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {VIEW_W:.2f} {VIEW_H:.2f}" width="{VIEW_W * 4:.0f}" height="{VIEW_H * 4:.0f}">
  <defs>
    <mask id="seam" maskUnits="userSpaceOnUse">
      <rect width="100%" height="100%" fill="#fff"/>
      <path d="{front}" fill="#000" stroke="#000" stroke-width="{GAP * 2:.2f}" stroke-linejoin="round"/>
    </mask>
  </defs>
  <g mask="url(#seam)">
    <path d="{blob_path(*BACK_XY)}" fill="{BACK}"/>
    {eye_rects(BACK_XY)}
  </g>
  <path d="{front}" fill="{FRONT}"/>
  {eye_rects(FRONT_XY)}
</svg>
"""


def blob_mask(px, py, x0, y0, grow=0.0):
    """Exact point-in-blob test in logo units; `grow` dilates the shape (for the seam)."""
    x, y = px - x0, py - y0
    rx_t, ry_t = W / 2 * S + grow, H / 2 * S + grow
    rx_b, ry_b = W * 0.45 * S + grow, H * 0.45 * S + grow
    cx = BW / 2
    top = (y < H / 2 * S) & (((x - cx) / rx_t) ** 2 + ((y - H / 2 * S) / ry_t) ** 2 <= 1)
    mid = (y >= H / 2 * S) & (y <= BH - H * 0.45 * S) & (x >= -grow) & (x <= BW + grow)
    yb = y - (BH - H * 0.45 * S)
    left = (x < W * 0.45 * S) & ((((x - W * 0.45 * S) / rx_b) ** 2 + (yb / ry_b) ** 2) <= 1)
    right = (x > BW - W * 0.45 * S) & ((((x - (BW - W * 0.45 * S)) / rx_b) ** 2 + (yb / ry_b) ** 2) <= 1)
    centre = (x >= W * 0.45 * S) & (x <= BW - W * 0.45 * S) & (y <= BH + grow)
    bottom = (yb > 0) & (left | right | centre)
    return top | mid | bottom


def eye_mask(px, py, xy):
    m = np.zeros_like(px, dtype=bool)
    for x, y, w, h in eyes(*xy):
        r = w / 2
        inx = (px >= x) & (px <= x + w)
        core = inx & (py >= y + r) & (py <= y + h - r)
        caps = ((px - (x + r)) ** 2 + (py - (y + r)) ** 2 <= r * r) | ((px - (x + r)) ** 2 + (py - (y + h - r)) ** 2 <= r * r)
        m |= core | caps
    return m


def raster(size, supersample=4):
    """Square, centred raster with transparent background."""
    n = size * supersample
    side = max(VIEW_W, VIEW_H)
    scale = side / n
    ox, oy = (side - VIEW_W) / 2, (side - VIEW_H) / 2
    ys, xs = np.mgrid[0:n, 0:n].astype(np.float64)
    px, py = (xs + 0.5) * scale - ox, (ys + 0.5) * scale - oy
    rgba = np.zeros((n, n, 4), dtype=np.float64)

    def paint(mask, hex_color):
        c = [int(hex_color[i:i + 2], 16) for i in (1, 3, 5)]
        rgba[mask, :3] = c
        rgba[mask, 3] = 255

    seam = blob_mask(px, py, *FRONT_XY, grow=GAP)
    paint(blob_mask(px, py, *BACK_XY) & ~seam, BACK)
    paint(eye_mask(px, py, BACK_XY) & ~seam, EYE)
    paint(blob_mask(px, py, *FRONT_XY), FRONT)
    paint(eye_mask(px, py, FRONT_XY), EYE)
    img = Image.fromarray(rgba.astype(np.uint8), "RGBA")
    return img.resize((size, size), Image.LANCZOS)


def main():
    root = Path(__file__).resolve().parents[1]
    (root / "assets").mkdir(exist_ok=True)
    (root / "assets" / "logo.svg").write_text(svg(), encoding="utf-8")
    big = raster(512)
    big.save(root / "assets" / "logo.png")
    icons = root / "apps" / "desktop" / "src-tauri" / "icons"
    big.save(icons / "icon.png")
    raster(256).save(icons / "icon.ico", sizes=[(16, 16), (24, 24), (32, 32), (48, 48), (64, 64), (128, 128), (256, 256)])
    print("wrote assets/logo.svg, assets/logo.png, icons/icon.png, icons/icon.ico")


if __name__ == "__main__":
    main()
