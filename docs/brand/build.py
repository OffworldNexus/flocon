# /// script
# requires-python = ">=3.12"
# dependencies = ["pillow", "resvg-py"]
# ///
"""Derive every brand asset from mascot.svg, the only drawing made by hand.

Run it after any change to the mascot or to the texts below:

    uv run docs/brand/build.py
"""

import io
import re
from pathlib import Path

import resvg_py
from PIL import Image

BRAND = Path(__file__).resolve().parent
HEADERS = BRAND.parents[1] / ".github" / "brand"

NAME = "flocon"
TAGLINE = "One flake. A whole filesystem."
FACTS = "ONE SQLITE FILE · FUSE · VIRTIO-FS"
SANS, MONO = "system-ui, sans-serif", "ui-monospace, monospace"

SKY, NAVY, SUN = "#81aec1", "#0e1b2e", "#e59438"
LIGHT = {"ground": "#e3f0f5", "ink": NAVY, "accent": "#8f4d0c", "muted": "#475c6d"}
DARK = {"ground": "#0b1522", "ink": "#eaf4f8", "accent": "#f0a94f", "muted": "#9db4c2"}

source = (BRAND / "mascot.svg").read_text()
shapes = {m[2]: m[0] for m in re.finditer(r'<(path|circle) id="([^"]+)"[^>]*/>', source)}


def pick(*names: str) -> str:
    """Shapes by name, without their ids: a page may inline several files."""
    return "\n    ".join(re.sub(r' id="[^"]+"', "", shapes[n]) for n in names)


BIRD = pick(*shapes)
# The head, cut at the shoulder. The wing goes along, as a collar.
HEAD = pick("underparts", "nape", "head", "wing", "secondaries", "wing-panel", "cheek", "bill-lower", "bill", "eye", "glint")


def svg(width: int, height: int, title: str, body: str) -> str:
    return (
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" '
        f'viewBox="0 0 {width} {height}" role="img" aria-label="{title}">\n  {body}\n</svg>\n'
    )


def text(x: int, y: int, size: float, fill: str, content: str, font: str = SANS, extra: str = "") -> str:
    return f'<text x="{x}" y="{y}" fill="{fill}" font-family="{font}" font-size="{size}"{extra}>{content}</text>\n  '


def nested(x: float, y: float, w: float, h: float, box: str, body: str) -> str:
    return f'<svg x="{x}" y="{y}" width="{w}" height="{h}" viewBox="{box}">\n    {body}\n  </svg>'


def header(c: dict[str, str]) -> str:
    return svg(960, 260, f"{NAME}: {TAGLINE}", "".join([
        f'<rect width="960" height="260" rx="8" fill="{c["ground"]}"/>\n  ',
        # The bird is white: it always stands on its sky.
        f'<path fill="{SKY}" d="M648 0H952A8 8 0 0 1 960 8V252A8 8 0 0 1 952 260H600Z"/>\n  ',
        f'<path fill="{SUN}" d="M40 38h40v4H40Z"/>\n  ',
        text(40, 110, 58, c["ink"], NAME, extra=' font-weight="800" letter-spacing="-2"'),
        text(42, 153, 22, c["accent"], TAGLINE),
        text(42, 210, 14, c["muted"], FACTS, MONO, ' letter-spacing="0.5"'),
        nested(664, 6, 250, 248, "44 84 884 860", BIRD),
    ]))


def social() -> str:
    c = LIGHT
    return svg(1280, 640, f"{NAME}: {TAGLINE}", "".join([
        f'<rect width="1280" height="640" fill="{c["ground"]}"/>\n  ',
        f'<path fill="{SKY}" d="M760 0H1280V640H640Z"/>\n  ',
        f'<path fill="{SUN}" d="M80 100h80v8H80Z"/>\n  ',
        text(78, 250, 124, c["ink"], NAME, extra=' font-weight="800" letter-spacing="-4"'),
        text(82, 322, 38, c["accent"], TAGLINE),
        text(82, 392, 26, c["ink"], "Mount it here, or boot a machine from it."),
        text(82, 430, 26, c["muted"], "Copy it, and you have a backup."),
        text(82, 540, 20, c["muted"], FACTS, MONO, ' letter-spacing="1"'),
        nested(726, 56, 540, 535, "44 84 884 860", BIRD),
    ]))


def favicon(radius: int) -> str:
    tile = f'<rect width="64" height="64" rx="{radius}" fill="{SKY}"/>'
    clip = f'<defs><clipPath id="t"><rect width="64" height="64" rx="{radius}"/></clipPath></defs>\n  '
    sun = f'<circle cx="26" cy="35" r="25" fill="{SUN}"/>'
    head = nested(0, 7, 64, 57, "514 92 391 348", HEAD)
    return svg(64, 64, NAME, f'{clip}<g clip-path="url(#t)">{tile}\n  {sun}\n  {head}</g>')


def render(content: str, width: int, height: int) -> Image.Image:
    return Image.open(io.BytesIO(bytes(resvg_py.svg_to_bytes(svg_string=content, width=width, height=height))))


def main() -> None:
    HEADERS.mkdir(parents=True, exist_ok=True)
    (HEADERS / "header-light.svg").write_text(header(LIGHT))
    (HEADERS / "header-dark.svg").write_text(header(DARK))
    (BRAND / "mascot-head.svg").write_text(
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="545 95 355 240" role="img" aria-label="{NAME}">\n    {HEAD}\n</svg>\n'
    )
    (BRAND / "favicon.svg").write_text(favicon(14))
    (BRAND / "social-card.svg").write_text(social())
    render(social(), 1280, 640).convert("RGB").save(BRAND / "social-card.png", optimize=True)
    render(favicon(14), 32, 32).save(BRAND / "favicon-32.png")
    render(favicon(14), 512, 512).save(BRAND / "icon-512.png", optimize=True)
    # iOS rounds the corners by itself.
    render(favicon(0), 180, 180).convert("RGB").save(BRAND / "apple-touch-icon.png", optimize=True)
    render(favicon(14), 256, 256).save(BRAND / "favicon.ico", sizes=[(16, 16), (32, 32), (48, 48)])


if __name__ == "__main__":
    main()
