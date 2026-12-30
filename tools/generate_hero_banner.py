"""Generate the GitHub README hero banner at ``assets/claudemonitor-hero.png``.

Composes the committed Terracotta Gauge application icon
(``rust/assets/app_icon_source.png``) with the ClaudeMonitor wordmark,
Claude & Codex tagline, and feature pills at 2x resolution, then downscales
with Lanczos resampling to 1200x520 for crisp anti-aliasing.

Requires Windows (uses Segoe UI from ``C:\\Windows\\Fonts``) and Pillow:
    uv run --no-project --with pillow python tools/generate_hero_banner.py
"""
from __future__ import annotations

import math
from pathlib import Path

from PIL import Image, ImageDraw, ImageFilter, ImageFont

WIDTH = 1200
HEIGHT = 520
SCALE = 2

BG_COLOR = (13, 17, 23)
BORDER_COLOR = (38, 44, 54)
TEXT_WHITE = (240, 246, 252)
TEXT_TERRACOTTA = (232, 134, 88)
TEXT_MUTED = (188, 198, 210)
TRACK_COLOR = (34, 40, 49)

ACCENT_START = (217, 119, 87)
ACCENT_END = (242, 163, 101)

PILLS: list[tuple[str, tuple[int, int, int], tuple[int, int, int]]] = [
    ("WINDOWS 10 / 11", (88, 166, 255), (20, 34, 52)),
    ("NATIVE RUST", (232, 134, 88), (44, 28, 22)),
    ("5H + 7D LIMITS", (227, 179, 65), (42, 34, 18)),
    ("MIT LICENSE", (63, 185, 80), (19, 38, 26)),
]


def _load_font(filename: str, size: int) -> ImageFont.FreeTypeFont:
    """Load a Windows system font at ``size`` pixels."""
    font_path = Path(r"C:\Windows\Fonts") / filename
    return ImageFont.truetype(str(font_path), size=size)


def _lerp_color(
    start: tuple[int, int, int],
    end: tuple[int, int, int],
    t: float,
) -> tuple[int, int, int]:
    """Linearly interpolate between two RGB colors."""
    t = max(0.0, min(1.0, t))
    return (
        round(start[0] + (end[0] - start[0]) * t),
        round(start[1] + (end[1] - start[1]) * t),
        round(start[2] + (end[2] - start[2]) * t),
    )


def _draw_ambient_glow(canvas: Image.Image, cx: int, cy: int, radius: int) -> None:
    """Paint a subtle warm radial glow behind the icon lockup."""
    glow = Image.new("RGBA", canvas.size, (0, 0, 0, 0))
    draw = ImageDraw.Draw(glow)
    steps = 36
    for i in range(steps, 0, -1):
        frac = i / steps
        r = int(radius * frac)
        alpha = int(18 * ((1.0 - frac) ** 2.2))
        if alpha <= 0:
            continue
        draw.ellipse(
            [cx - r, cy - r, cx + r, cy + r],
            fill=(226, 131, 89, alpha),
        )
    canvas.alpha_composite(glow)


def _draw_gradient_bar(
    canvas: Image.Image,
    x0: int,
    y0: int,
    x1: int,
    y1: int,
    radius: int,
) -> None:
    """Draw a horizontal rounded bar filled with the terracotta-to-amber gradient."""
    w = max(1, x1 - x0)
    h = max(1, y1 - y0)
    bar = Image.new("RGBA", (w, h), (0, 0, 0, 0))
    bdraw = ImageDraw.Draw(bar)
    for x in range(w):
        color = _lerp_color(ACCENT_START, ACCENT_END, x / max(1, w - 1))
        bdraw.line([(x, 0), (x, h - 1)], fill=color + (255,))

    mask = Image.new("L", (w, h), 0)
    ImageDraw.Draw(mask).rounded_rectangle([0, 0, w - 1, h - 1], radius=radius, fill=255)
    bar.putalpha(mask)
    canvas.alpha_composite(bar, (x0, y0))


def _paste_icon_with_shadow(
    canvas: Image.Image,
    icon_source: Image.Image,
    x: int,
    y: int,
    size: int,
) -> None:
    """Composite the app icon onto ``canvas`` with a soft drop shadow."""
    icon = icon_source.resize((size, size), Image.Resampling.LANCZOS)
    pad = 40
    shadow = Image.new("RGBA", (size + pad * 2, size + pad * 2), (0, 0, 0, 0))
    alpha = icon.getchannel("A")
    black = Image.new("RGBA", (size, size), (0, 0, 0, 150))
    black.putalpha(alpha.point(lambda a: int(a * 0.55)))
    shadow.paste(black, (pad, pad + 10))
    shadow = shadow.filter(ImageFilter.GaussianBlur(radius=16))
    canvas.alpha_composite(shadow, (x - pad, y - pad))
    canvas.alpha_composite(icon, (x, y))


def render_hero(icon_path: Path) -> Image.Image:
    """Render the 1200x520 hero banner image."""
    w, h = WIDTH * SCALE, HEIGHT * SCALE
    canvas = Image.new("RGBA", (w, h), BG_COLOR + (255,))
    draw = ImageDraw.Draw(canvas)

    # Outer frame border.
    margin = 16 * SCALE
    draw.rounded_rectangle(
        [margin, margin, w - margin - 1, h - margin - 1],
        radius=12 * SCALE,
        fill=BG_COLOR + (255,),
        outline=BORDER_COLOR + (255,),
        width=2,
    )

    # Subtle top accent rule echoing the terracotta gauge arc.
    rule_y = 44 * SCALE
    rule_x0 = 42 * SCALE
    rule_x1 = w - 42 * SCALE
    draw.rounded_rectangle(
        [rule_x0, rule_y, rule_x1, rule_y + 3 * SCALE],
        radius=2 * SCALE,
        fill=TRACK_COLOR + (255,),
    )
    _draw_gradient_bar(
        canvas,
        rule_x0,
        rule_y,
        rule_x0 + 180 * SCALE,
        rule_y + 3 * SCALE,
        radius=2 * SCALE,
    )

    # Wordmark lockup metrics.
    title_font = _load_font("segoeuib.ttf", 88 * SCALE)
    tagline_font = _load_font("segoeui.ttf", 27 * SCALE)
    pill_font = _load_font("segoeuib.ttf", 15 * SCALE)

    icon_size = 164 * SCALE
    icon_gap = 34 * SCALE
    claude_text = "Claude"
    monitor_text = "Monitor"

    claude_w = round(draw.textlength(claude_text, font=title_font))
    monitor_w = round(draw.textlength(monitor_text, font=title_font))
    wordmark_w = claude_w + monitor_w

    lockup_w = icon_size + icon_gap + wordmark_w
    lockup_x = (w - lockup_w) // 2
    lockup_y = 102 * SCALE

    # Subtle radial glow centered behind the icon.
    _draw_ambient_glow(
        canvas,
        cx=lockup_x + icon_size // 2,
        cy=lockup_y + icon_size // 2,
        radius=240 * SCALE,
    )

    icon_source = Image.open(icon_path).convert("RGBA")
    _paste_icon_with_shadow(canvas, icon_source, lockup_x, lockup_y, icon_size)

    # Vertically center the wordmark against the icon's optical center.
    text_box = draw.textbbox((0, 0), "ClaudeMonitor", font=title_font)
    text_h = text_box[3] - text_box[1]
    text_x = lockup_x + icon_size + icon_gap
    text_y = lockup_y + (icon_size - text_h) // 2 - text_box[1]

    draw.text((text_x, text_y), claude_text, font=title_font, fill=TEXT_WHITE + (255,))
    draw.text(
        (text_x + claude_w, text_y),
        monitor_text,
        font=title_font,
        fill=TEXT_TERRACOTTA + (255,),
    )

    # Tagline centered below the lockup.
    tagline = "Claude & Codex usage limits, right in your Windows taskbar."
    tag_box = draw.textbbox((0, 0), tagline, font=tagline_font)
    tag_w = tag_box[2] - tag_box[0]
    tag_x = (w - tag_w) // 2
    tag_y = 314 * SCALE
    draw.text((tag_x, tag_y), tagline, font=tagline_font, fill=TEXT_MUTED + (255,))

    # Feature pills row.
    pill_pad_x = 18 * SCALE
    pill_h = 36 * SCALE
    pill_gap = 14 * SCALE
    pill_widths: list[int] = []
    for label, _fg, _bg in PILLS:
        lbox = draw.textbbox((0, 0), label, font=pill_font)
        pill_widths.append((lbox[2] - lbox[0]) + pill_pad_x * 2)

    total_pills_w = sum(pill_widths) + pill_gap * (len(PILLS) - 1)
    px = (w - total_pills_w) // 2
    py = 382 * SCALE

    for (label, fg, bg), pw in zip(PILLS, pill_widths, strict=True):
        border = tuple(int(math.floor(c * 0.65)) for c in fg) + (255,)
        draw.rounded_rectangle(
            [px, py, px + pw, py + pill_h],
            radius=7 * SCALE,
            fill=bg + (255,),
            outline=border,
            width=2,
        )
        lbox = draw.textbbox((0, 0), label, font=pill_font)
        lw = lbox[2] - lbox[0]
        lh = lbox[3] - lbox[1]
        lx = px + (pw - lw) // 2 - lbox[0]
        ly = py + (pill_h - lh) // 2 - lbox[1]
        draw.text((lx, ly), label, font=pill_font, fill=fg + (255,))
        px += pw + pill_gap

    # Bottom subtle meter bar echoing the Usage Card.
    bar_y = h - 48 * SCALE
    bar_x0 = 42 * SCALE
    bar_x1 = w - 42 * SCALE
    bar_h = 4 * SCALE
    draw.rounded_rectangle(
        [bar_x0, bar_y, bar_x1, bar_y + bar_h],
        radius=2 * SCALE,
        fill=TRACK_COLOR + (255,),
    )
    _draw_gradient_bar(
        canvas,
        bar_x0,
        bar_y,
        bar_x0 + int((bar_x1 - bar_x0) * 0.72),
        bar_y + bar_h,
        radius=2 * SCALE,
    )

    return canvas.convert("RGB").resize((WIDTH, HEIGHT), Image.Resampling.LANCZOS)


def main() -> None:
    """Write ``assets/claudemonitor-hero.png``."""
    repo_root = Path(__file__).resolve().parent.parent
    icon_path = repo_root / "rust" / "assets" / "app_icon_source.png"
    out_path = repo_root / "assets" / "claudemonitor-hero.png"
    hero = render_hero(icon_path)
    hero.save(out_path, format="PNG", optimize=True)
    print(f"Wrote {out_path} ({out_path.stat().st_size} bytes)")


if __name__ == "__main__":
    main()
