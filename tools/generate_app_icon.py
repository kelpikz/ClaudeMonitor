"""Generate the Windows application icon assets from ``rust/assets/app_icon_source.png``.

Produces:
- ``rust/assets/ClaudeMonitor.ico`` — multi-resolution Windows icon (16..256 px)
- ``rust/assets/app_icon.png`` — 64x64 RGBA PNG embedded as the Slint Settings window icon

Run with Pillow installed:
    uv run --no-project --with pillow python tools/generate_app_icon.py
"""
from __future__ import annotations

from pathlib import Path

from PIL import Image

ICO_SIZES = [
    (16, 16),
    (24, 24),
    (32, 32),
    (48, 48),
    (64, 64),
    (128, 128),
    (256, 256),
]
WINDOW_ICON_SIZE = 64


def load_source_icon(source_path: Path) -> Image.Image:
    """Load the master RGBA application icon artwork."""
    return Image.open(source_path).convert("RGBA")


def main() -> None:
    """Write ``rust/assets/ClaudeMonitor.ico`` and ``rust/assets/app_icon.png``."""
    repo_root = Path(__file__).resolve().parent.parent
    assets_dir = repo_root / "rust" / "assets"
    source_path = assets_dir / "app_icon_source.png"
    master = load_source_icon(source_path)

    ico_path = assets_dir / "ClaudeMonitor.ico"
    largest_size = max(width for width, _height in ICO_SIZES)
    master.resize((largest_size, largest_size), Image.Resampling.LANCZOS).save(
        ico_path,
        format="ICO",
        sizes=ICO_SIZES,
    )

    png_path = assets_dir / "app_icon.png"
    master.resize((WINDOW_ICON_SIZE, WINDOW_ICON_SIZE), Image.Resampling.LANCZOS).save(
        png_path,
        format="PNG",
    )
    print(f"Wrote {ico_path} ({ico_path.stat().st_size} bytes)")
    print(f"Wrote {png_path} ({png_path.stat().st_size} bytes)")


if __name__ == "__main__":
    main()
