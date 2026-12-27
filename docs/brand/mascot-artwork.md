# Snow bunting mascot artwork

Flocon's mascot is a male **snow bunting** (*Plectrophenax nivalis*) in breeding plumage, drawn in the house style of the
Offworld Nexus birds: flat, geometric, like a Saul Bass airline poster, with a handful of silkscreen colours.

![The snow bunting mascot](mascot.svg){ width=320 }

## Why a snow bunting

"Flocon" is French for snowflake, and the snow bunting is nicknamed the snowflake. It is a small bird that carries a
whole winter, as one file carries a whole system. It also nests further north than any other songbird, and is still there
after the storm.

It wears a six-armed flake on its back. Tagline: **One flake. A whole filesystem.**

Mascots of other projects, to avoid: barn swallow, Eurasian nuthatch, European bee-eater, spectacled weaver.

## Reference

Generated with **Nano Banana Pro** (`gemini-3-pro-image`, square, 2K). One prompt, four candidates. The first was kept as
[`mascot-reference.png`](mascot-reference.png), for the clearest wing pattern and the simplest shapes.

??? note "The prompt"

    > Flat geometric illustration of a male snow bunting (Plectrophenax nivalis) in breeding plumage, in the style of a 1960s Saul Bass airline travel poster and mid-century silkscreen prints. The bird stands on a small rounded mound of snow, three-quarter profile facing right, alert, head raised, chest full.
    >
    > Anatomy must be unmistakably a snow bunting: small plump round body, rounded head with almost no neck, short stubby conical black bill, short legs. Pure snow-white head, breast, belly and flanks. Black back. The folded wing has a large clean white panel at the shoulder and long black primary feathers pointing back and down to the left. Short tail, black in the centre with a white outer edge. The eye is a solid black dot with a tiny white highlight. One single small geometric six-armed snowflake, cut from straight bars, sits as a white emblem inside the black part of the back.
    >
    > Style: bold Saul Bass poster geometry. The bird is built from a few large shapes cut from circles, arcs, and straight diagonal cuts, like cut paper. Confident, slightly angular, iconic, simple enough to read as a logo. Feet are two simple dark wedge shapes, not detailed claws. Big flat colour shapes with crisp hard edges, exactly six flat colours: snow white, very pale ice blue (for the shaded side of the belly and the shadow of the snow mound), black-navy ink, slate blue (secondary wing feathers), warm orange-ochre (a small cheek patch and the setting sun disc behind the bird), dark grey. No gradients, no texture, no shading, no outlines, no strokes, no text, no border. Plain flat mid-tone glacier blue background so that the white bird stands out clearly. The bird is centred, filling about two thirds of the square with a generous margin. Square 1:1 composition; the whole bird sits inside the frame.

## Drawing

`mascot.svg` was written by hand in the 1024 × 1024 coordinates of the reference, reading points off enlarged crops with a
grid. It has no traced path, embedded bitmap, gradient, filter or stroke. With each pixel matched to its nearest colour,
1.1% of them differ from the reference, all along edges.

Two shapes that only touch let the background show through the line between them. So no two shapes share an edge: one
always runs under the other. Keep this in mind when you move a point.

## Colours

| Name | Hex | Used for |
| --- | --- | --- |
| Glacier | `#81aec1` | The sky behind the bird |
| Night | `#0e1b2e` | Back, tail, bill, eye |
| Snow | `#fefefd` | Head, wing panel |
| Ice | `#d1eaf1` | Nape, underparts, the flake |
| Drift | `#d2e9ef` | The mound |
| Slate | `#648499` | Secondary feathers, shadow |
| Low sun | `#e59438` | The sun, the cheek |
| Stone | `#494949` | Bill, legs |

The documentation uses these, darker or lighter where text needs contrast. They are in `docs/stylesheets/extra.css`, and
every pair of text and background there has a contrast of at least 6:1.

## Files

`mascot.svg` is the only drawing. [`build.py`](build.py) derives everything else from it:

```bash
uv run docs/brand/build.py
```

| File | What |
| --- | --- |
| [`mascot.svg`](mascot.svg) | The whole bird, on a transparent background |
| [`mascot-head.svg`](mascot-head.svg) | The head, for small sizes |
| [`favicon.svg`](favicon.svg) and the PNG and ICO icons | The head on a tile, also in the header of this site |
| [`social-card.png`](social-card.png) | The image shown with links, 1280 × 640 |
| `.github/brand/header-*.svg` | The banner of the README |

## Using it

- **The bird is white: it stands on glacier blue or on its sun, never on white.** On dark backgrounds the head can stand
  alone.
- Under 96 pixels, use the head.
- Do not recolour it, flip it, rotate it or stretch it, add effects, or write over it.
