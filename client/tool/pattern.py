"""Фон списка чатов NetLyro: бесшовная плитка из мелких значков на тему общения.

Значки нарисованы для NetLyro (линии в квадрате 24×24), расставлены случайно, но без наложений, с учётом
«завёрнутых» краёв — плитка повторяется без швов. Запуск: `python3 tool/pattern.py` — перерисует
`assets/pattern.png` (плитка 360×360 точек при плотности ×3; цвет и прозрачность — ниже). Нужен rsvg-convert.
"""
import pathlib, random, subprocess, sys, tempfile

COLOR = "#7DD3FC"   # светло-голубой, как акцент приложения
OPACITY = 0.14      # неярко: список должен читаться

ICONS = {
    "bubble": '<path d="M4 5h16a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H10l-5 4v-4H4a2 2 0 0 1-2-2V7a2 2 0 0 1 2-2z"/>',
    "typing": '<path d="M4 5h16a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H10l-5 4v-4H4a2 2 0 0 1-2-2V7a2 2 0 0 1 2-2z"/><path d="M8 11h.01M12 11h.01M16 11h.01" stroke-width="2.6"/>',
    "dialog": '<path d="M3 3h11a2 2 0 0 1 2 2v6a2 2 0 0 1-2 2H8l-4 3v-3H3a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2z"/><path d="M19 8h1a2 2 0 0 1 2 2v6a2 2 0 0 1-2 2h-1v3l-4-3h-4a2 2 0 0 1-2-2v-1"/>',
    "phone": '<path d="M5 3h3l2 5-2.5 1.5a11 11 0 0 0 5 5L14 12l5 2v3a2 2 0 0 1-2 2A15 15 0 0 1 3 5a2 2 0 0 1 2-2z"/>',
    "envelope": '<rect x="3" y="6" width="18" height="12" rx="1.5"/><path d="M3.5 7l8.5 6.5L20.5 7"/>',
    "plane": '<path d="M22 2L11 13"/><path d="M22 2l-7 20-4-9-9-4z"/>',
    "mic": '<rect x="9" y="3" width="6" height="11" rx="3"/><path d="M5 11a7 7 0 0 0 14 0M12 18v3M9 21h6"/>',
    "headphones": '<path d="M4 15v-3a8 8 0 0 1 16 0v3"/><path d="M4 15h3v6H5a1 1 0 0 1-1-1zM20 15h-3v6h2a1 1 0 0 0 1-1z"/>',
    "bell": '<path d="M6 16v-5a6 6 0 0 1 12 0v5l2 2H4z"/><path d="M10 20.5a2 2 0 0 0 4 0"/>',
    "at": '<circle cx="12" cy="12" r="3.6"/><path d="M15.6 8.5v4.5a2.6 2.6 0 0 0 5.2 0V12a8.8 8.8 0 1 0-3.5 7"/>',
    "heart": '<path d="M12 20s-7-4.4-8.8-8.6A4.6 4.6 0 0 1 12 7.2a4.6 4.6 0 0 1 8.8 4.2C19 15.6 12 20 12 20z"/>',
    "smile": '<circle cx="12" cy="12" r="9"/><path d="M8.3 14a4.2 4.2 0 0 0 7.4 0"/><path d="M9 9.6h.01M15 9.6h.01" stroke-width="2.4"/>',
    "clip": '<path d="M20 11.5l-8.2 8.2a5 5 0 0 1-7.1-7.1l9.2-9.2a3.4 3.4 0 0 1 4.8 4.8l-9.2 9.2a1.8 1.8 0 0 1-2.5-2.5l8.3-8.3"/>',
    "lock": '<rect x="5.5" y="11" width="13" height="10" rx="2"/><path d="M8.5 11V8a3.5 3.5 0 0 1 7 0v3M12 15v2.5"/>',
    "wifi": '<path d="M2.5 9a14 14 0 0 1 19 0M5.5 12.5a9.5 9.5 0 0 1 13 0M8.8 16a5 5 0 0 1 6.4 0"/><path d="M12 19.5h.01" stroke-width="2.6"/>',
    "video": '<rect x="2.5" y="6.5" width="13" height="11" rx="2"/><path d="M15.5 10.5l6-3.5v10l-6-3.5"/>',
    "camera": '<path d="M3 8.5h4l2-3h6l2 3h4V19H3z"/><circle cx="12" cy="13.3" r="3.4"/>',
    "checks": '<path d="M2 13.5l4 4 8.5-9.5M11 16.5l1 1 8.5-9.5"/>',
    "globe": '<circle cx="12" cy="12" r="9"/><path d="M3 12h18M12 3c3 3.5 3 14.5 0 18M12 3c-3 3.5-3 14.5 0 18"/>',
    "link": '<path d="M10 14a4 4 0 0 0 5.7 0l3-3a4 4 0 0 0-5.7-5.7l-1 1"/><path d="M14 10a4 4 0 0 0-5.7 0l-3 3a4 4 0 0 0 5.7 5.7l1-1"/>',
    "star": '<path d="M12 3.5l2.6 5.3 5.8.8-4.2 4.1 1 5.8L12 16.8l-5.2 2.7 1-5.8-4.2-4.1 5.8-.8z"/>',
    "quote": '<path d="M5 17c2.6-.9 4-2.8 4-5.6V7H5v4.4h4M15 17c2.6-.9 4-2.8 4-5.6V7h-4v4.4h4"/>',
    "hash": '<path d="M5 9h15M4 15h15M10.5 4l-2 16M16 4l-2 16"/>',
    "photo": '<rect x="3" y="5" width="18" height="14" rx="2"/><path d="M3.5 16.5l5-5 4 4 3-3 5 5"/><circle cx="15.8" cy="9" r="1.4"/>',
    "music": '<path d="M9 17.5V5.5l10-2v12"/><circle cx="6.5" cy="17.5" r="2.5"/><circle cx="16.5" cy="15.5" r="2.5"/>',
    "pin": '<path d="M12 21s-6.2-5.8-6.2-11a6.2 6.2 0 0 1 12.4 0c0 5.2-6.2 11-6.2 11z"/><circle cx="12" cy="10" r="2.2"/>',
    "smartphone": '<rect x="6.5" y="2.5" width="11" height="19" rx="2"/><path d="M11 18.3h2"/>',
    "laptop": '<rect x="5" y="5" width="14" height="10" rx="1.2"/><path d="M2.5 19h19l-2-4h-15z"/>',
    "p2p": '<circle cx="5" cy="6" r="2.2"/><circle cx="19" cy="6" r="2.2"/><circle cx="12" cy="18.5" r="2.2"/><path d="M7.2 6h9.6M6.2 8l4.6 8.5M17.8 8l-4.6 8.5"/>',
    "shield": '<path d="M12 3l7.5 2.8V12c0 4.6-3.2 7.8-7.5 9-4.3-1.2-7.5-4.4-7.5-9V5.8z"/><path d="M9 12.2l2.1 2.1 4-4.2"/>',
    "wave": '<path d="M3 12h1.5M7 8.5v7M10.5 5v14M14 8v8M17.5 10v4M21 12h0"/>',
    "key": '<circle cx="8" cy="15.5" r="4"/><path d="M10.9 12.6L20 3.5M16.5 7l2.5 2.5M14.3 9.2l2 2"/>',
    "send_bubble": '<path d="M12 3a9 8 0 0 0-7.6 12.3L3 20l4.8-1.5A9 8 0 1 0 12 3z"/>',
    "emoji_wink": '<circle cx="12" cy="12" r="9"/><path d="M8.3 14a4.2 4.2 0 0 0 7.4 0M8 9.8h2.2"/><path d="M15 9.6h.01" stroke-width="2.4"/>',
    "antenna": '<path d="M12 11v10M9 21h6"/><circle cx="12" cy="9" r="1.6"/><path d="M8.2 5.2a5.4 5.4 0 0 0 0 7.6M15.8 5.2a5.4 5.4 0 0 1 0 7.6M5.4 2.4a9.3 9.3 0 0 0 0 13.2M18.6 2.4a9.3 9.3 0 0 1 0 13.2"/>',
    "sticker": '<path d="M5 3h14a2 2 0 0 1 2 2v9l-7 7H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2z"/><path d="M21 14h-5a2 2 0 0 0-2 2v5"/>',
}
FILLERS = {
    "dot": '<circle cx="12" cy="12" r="1.4" fill="currentColor" stroke="none"/>',
    "plus": '<path d="M12 8v8M8 12h8"/>',
    "spark": '<path d="M12 5v14M5 12h14M8 8l8 8M16 8l-8 8" stroke-width="1.2"/>',
    "ring": '<circle cx="12" cy="12" r="3"/>',
}


def tile(w=360, h=360, seed=7, min_d=37, size=(16, 22), filler_d=19, stroke=1.6):
    rnd = random.Random(seed)

    def far(p, pts, d):
        for q in pts:
            dx = abs(p[0] - q[0]); dx = min(dx, w - dx)
            dy = abs(p[1] - q[1]); dy = min(dy, h - dy)
            if dx * dx + dy * dy < d * d:
                return False
        return True

    pts = []  # значки: равномерно, без наложений, с учётом «завёрнутых» краёв (плитка бесшовная)
    for _ in range(20000):
        p = (rnd.uniform(0, w), rnd.uniform(0, h))
        if far(p, pts, min_d):
            pts.append(p)
    fill = []  # мелочь между значками
    for _ in range(20000):
        p = (rnd.uniform(0, w), rnd.uniform(0, h))
        if far(p, pts, filler_d + 6) and far(p, fill, filler_d):
            fill.append(p)
    names = list(ICONS)
    rnd.shuffle(names)
    out = []

    def place(x, y, body, s, rot):
        k = s / 24
        for ox in (-w, 0, w):
            for oy in (-h, 0, h):
                X, Y = x + ox, y + oy
                if -s < X < w + s and -s < Y < h + s:
                    out.append(f'<g transform="translate({X:.1f} {Y:.1f}) rotate({rot:.0f}) scale({k:.3f}) translate(-12 -12)">{body}</g>')

    for i, (x, y) in enumerate(pts):
        place(x, y, ICONS[names[i % len(names)]], rnd.uniform(*size), rnd.uniform(-28, 28))
    fn = list(FILLERS)
    for (x, y) in fill:
        place(x, y, FILLERS[rnd.choice(fn)], rnd.uniform(9, 12), rnd.uniform(0, 90))
    return (f'<g fill="none" stroke="currentColor" stroke-width="{stroke}" stroke-linecap="round" '
            f'stroke-linejoin="round">' + "".join(out) + "</g>", len(pts), len(fill))


if __name__ == "__main__":
    W = H = 360
    body, n, f = tile(W, H)
    svg = (f'<svg xmlns="http://www.w3.org/2000/svg" width="{W * 3}" height="{H * 3}" viewBox="0 0 {W} {H}">'
           f'<g color="{COLOR}" opacity="{OPACITY}">{body}</g></svg>')
    out = pathlib.Path(__file__).resolve().parent.parent / "assets" / "pattern.png"
    with tempfile.NamedTemporaryFile("w", suffix=".svg", delete=False) as t:
        t.write(svg)
    subprocess.run(["rsvg-convert", "-w", str(W * 3), "-h", str(H * 3), t.name, "-o", str(out)], check=True)
    print(f"{out}: значков {n}, мелочи {f}", file=sys.stderr)
