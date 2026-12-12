#!/usr/bin/env python3
"""Generate script-free GitHub images from our synthetic daily report. Stdlib only."""
import json
from pathlib import Path
from random import Random

ROOT = Path(__file__).resolve().parents[1]
ASSETS = ROOT / "assets"
DAY = json.loads((ROOT / "demo/fixtures/daily.json").read_text())["daily"][-1]
TOTAL = DAY["totalTokens"]
START = next(row["totalTokens"] for row in DAY["agents"] if row["agent"] == "codex")

# Original italic logotype. 80 units to the ascender, 60 to the x-height.
GLYPHS = {
    "t": (47, "M7 5H29V20H46V37H29V58Q29 63 34 63H45V80H25Q7 80 7 63V37H0V20H7Z"),
    "u": (65, "M2 20H24V56Q24 63 31 63H34Q41 63 41 55V20H63V80H42V73Q37 81 22 81Q2 81 2 61Z"),
    "r": (45, "M2 20H23V29Q27 19 39 19H45V40H34Q24 40 24 51V80H2Z"),
    "b": (68, "M2 0H24V26Q30 19 42 19Q66 19 66 46V54Q66 81 41 81Q29 81 23 74V80H2Z"
              "M24 46V55Q24 64 33 64H35Q44 64 44 54V46Q44 36 35 36H33Q24 36 24 46Z"),
    "o": (68, "M1 47Q1 19 31 19H37Q67 19 67 47V53Q67 81 37 81H31Q1 81 1 53Z"
              "M24 46V54Q24 64 33 64H35Q44 64 44 54V46Q44 36 35 36H33Q24 36 24 46Z"),
    "k": (65, "M2 0H24V41L39 20H65L43 47L66 80H40L28 61L24 66V80H2Z"),
    "e": (66, "M65 55H23Q23 65 34 65Q41 65 43 61H64Q61 81 34 81Q1 81 1 53V47Q1 19 33 19Q65 19 65 47Z"
              "M23 43H43Q43 34 33 34Q23 34 23 43Z"),
    "n": (65, "M2 20H23V27Q29 19 43 19Q63 19 63 39V80H41V44Q41 37 34 37H31Q24 37 24 45V80H2Z"),
    "s": (61, "M59 39H38Q38 33 30 33Q23 33 23 37Q23 40 30 41L42 43Q60 45 60 61Q60 81 30 81Q1 81 1 60H23"
              "Q23 67 31 67Q39 67 39 63Q39 60 31 59L19 57Q2 54 2 39Q2 19 30 19Q59 19 59 39Z"),
}


def logotype(x, y, width):
    cursor, paths = 0, []
    for i, char in enumerate("turbotokens"):
        advance, path = GLYPHS[char]
        fill = "#f5fcf9" if i < 5 else "#70ffbb"
        paths.append(f'<path fill="{fill}" transform="translate({cursor})" d="{path}"/>')
        cursor += advance + 2
    scale = width / (cursor + 16)
    return (f'<g transform="translate({x} {y}) scale({scale:.5f}) translate(16) skewX(-12)" '
            f'fill-rule="evenodd">\n' + "\n".join(paths) + "\n</g>")


# A single loop. The first incoming streak leads the counter by 300 ms.
# The blade pitch divides the total rotation, so there is no cut at the seam.
MOTION = """

  .rotor { animation:spin 6s linear infinite }
  .trail { animation:flow 6s linear infinite }
  .ring { animation:trace 6s linear infinite }
  .roll { animation:roll 6s linear infinite }
  .flash { animation:light 6s infinite }
  @keyframes spin {
    0% { transform:rotate(0deg); animation-timing-function:cubic-bezier(.5,.12,.7,.4) }
    24% { transform:rotate(60deg); animation-timing-function:cubic-bezier(.19,.50,.5,.78) }
    56% { transform:rotate(195deg); animation-timing-function:cubic-bezier(.3,.68,.55,.91) }
    100% { transform:rotate(240deg) }
  }
  @keyframes flow {
    0% { transform:translateX(-365px);opacity:0 }
    2% { opacity:.88 }
    8% { opacity:.8 }
    9.17%,100% { transform:translateX(250px);opacity:0 }
  }
  @keyframes trace {
    0%,5% { stroke-dashoffset:1232px;opacity:0 }
    10% { opacity:1 }
    35.833%,76% { stroke-dashoffset:0;opacity:1 }
    93%,100% { stroke-dashoffset:0;opacity:0 }
  }
  @keyframes roll {
    0%,5% { transform:translateY(1320px); animation-timing-function:steps(33,end) }
    32.5%,93% { transform:translateY(0); opacity:1 }
    97% { opacity:0; transform:translateY(0) }
    97.1% { opacity:0; transform:translateY(1320px) }
    100% { opacity:1; transform:translateY(1320px) }
  }
  @keyframes light {
    0%,100% { opacity:.25 }
    25% { opacity:.9 }
    58% { opacity:.38 }
  }

"""

PAINT = """
<radialGradient id="aura">
  <stop stop-color="#00775b"/><stop offset=".47" stop-color="#0a513d"/>
  <stop offset=".69" stop-color="#06251f"/><stop offset="1" stop-color="#030807" stop-opacity="0"/>
</radialGradient>
<linearGradient id="rim" x1=".17" y1="0" x2=".85" y2="1">
  <stop stop-color="#e0ffec"/><stop offset=".13" stop-color="#55ebaf"/>
  <stop offset=".37" stop-color="#095c4f"/><stop offset=".57" stop-color="#102f2a"/>
  <stop offset=".78" stop-color="#40efab"/><stop offset="1" stop-color="#edfff1"/>
</linearGradient>
<linearGradient id="metal" x1=".13" y1=".03" x2=".87" y2=".94">
  <stop stop-color="#1c8a6a"/><stop offset=".14" stop-color="#86ffd1"/>
  <stop offset=".24" stop-color="#dcffee"/><stop offset=".4" stop-color="#1ca273"/>
  <stop offset=".56" stop-color="#087d5b"/><stop offset=".78" stop-color="#6dffc1"/>
  <stop offset=".98" stop-color="#006349"/>
</linearGradient>
<linearGradient id="face" gradientUnits="userSpaceOnUse" x1="120" y1="0" x2="158" y2="69">
  <stop stop-color="#fff"/><stop offset=".21" stop-color="#cecece"/>
  <stop offset=".7" stop-color="#565656"/><stop offset="1" stop-color="#121212"/>
</linearGradient>
<radialGradient id="depth">
  <stop offset=".22" stop-color="#001410"/><stop offset=".36" stop-color="#041813" stop-opacity=".08"/>
  <stop offset=".62" stop-color="#0a4536" stop-opacity=".01"/>
  <stop offset=".95" stop-color="#000c07" stop-opacity=".78"/>
</radialGradient>
<linearGradient id="ray">
  <stop stop-color="#14d88b" stop-opacity="0"/><stop offset=".8" stop-color="#15f38d"/>
  <stop offset="1" stop-color="#d8fff6"/>
</linearGradient>

<path id="fin" d="M44 -13 Q90 -65 181 4 Q180 15 176 30 Q110 -38 46 -7Z"
  fill="url(#face)" stroke="#151515" stroke-width="1.2"/>
<path id="edge" d="M44 -13 Q90 -65 181 4 L178 4 Q93 -60 44 -13" fill="#fff"/>
"""


def repeat(mark, count):
    return "\n".join(f'<use xlink:href="#{mark}" transform="rotate({360 * i / count:g})"/>' for i in range(count))


def blades():
    return f"""<mask id="blades" maskUnits="userSpaceOnUse" x="-200" y="-200" width="400" height="400">
<g class="rotor">
{repeat("fin", 24)}
{repeat("edge", 24)}
</g>
</mask>"""


def rotor(x, y, scale):
    # Geometry turns inside the mask. The light remains fixed in world space.
    return f"""<g transform="translate({x} {y}) scale({scale}) skewX(-12) scale(.93 1)">
<circle r="365" fill="url(#aura)" class="flash"/>
<g fill="none" stroke="#39876b">
<circle r="278" stroke-width=".65" opacity=".52"/>
<circle r="253" stroke-dasharray="1 12.247" stroke-width="7" opacity=".57"/>
<circle r="236" stroke-width=".65"/>
<circle r="217" stroke-width="18" stroke-dasharray="1.7 5.4" opacity=".54"/>
<circle r="217" stroke-width="18" stroke-dasharray="3 167.43" stroke="#a0ffd2"/>
<circle r="201" stroke-width="1" stroke="#44bc91"/>
</g>
<circle r="188" fill="#020a08" stroke="url(#rim)" stroke-width="6"/>
<circle r="196" class="ring" fill="none" stroke="#64ffc0" stroke-width="4" stroke-dasharray="1232"
  transform="rotate(150)" opacity="0"/>
<g mask="url(#blades)">
<circle r="183" fill="url(#metal)"/>
<circle r="183" fill="url(#depth)"/>
</g>
<g stroke="url(#rim)" fill="none">
<circle r="182" stroke-width="2"/><circle r="175" stroke-width=".8"/>
<circle r="53" stroke-width="1.6"/><circle r="47" stroke-width="2" fill="#061914"/>
<circle r="39" stroke-width=".8" opacity=".7"/>
</g>
<path d="M-25 -16H-12L3 0L-12 16H-25L-10 0ZM-4 -16H9L24 0L9 16H-4L11 0Z" fill="#91ffd0"/>
</g>"""


def streaks(x, y, height):
    rng = Random(17)
    lines = []
    for i in range(48):
        width = rng.randrange(65, 375)
        px = x - rng.randrange(145, 250) - width
        py = y + rng.randrange(-height // 2, height // 2)
        opacity = rng.uniform(0.035, .19)
        lines.append(f'<path d="M{px} {py}h{width}v1h-{width}Z" fill="url(#ray)" opacity="{opacity:.2f}"/>')
        if i < 16:
            lines.append(f'<rect class="trail" x="{px + 150}" y="{py}" width="{width // 2}" height="2" '
                         f'fill="url(#ray)" opacity="0" style="animation-delay:{i * .06:.2f}s"/>')
    return '<g mask="url(#fade)">\n' + "\n".join(lines) + "\n</g>"


def counter(x, y, scale, still):
    # 33 ticks at 20 Hz. Step whole numbers to keep each frame readable.
    # The last frame and static fallback are the exact daily CLI total.
    ticks = []
    for step in range(1 if still else 34):
        value = round(TOTAL - (TOTAL - START) * (step / 33) ** 3)
        ticks.append(f'<text x="170" y="{27 - 40*step}">{value:,}</text>')
    return (f'<g transform="translate({x} {y}) scale({scale})" fill="#d9ffec" font-weight="600" '
            'font-size="33" text-anchor="end" clip-path="url(#window)">\n'
            '<g class="roll">' + "\n".join(ticks) + "</g></g>")


def banner(*, mobile=False, social=False, still=False):
    w, h = (720, 380) if mobile else (1280, 640 if social else 360)
    x, y, zoom = (610, 331, .80) if mobile else (1034, h//2, 1.19 if social else 1)
    offset = 108 if social else 0
    font = "ui-monospace,SFMono-Regular,Menlo,Consolas,monospace"
    styles = "" if social or still else f"<style>{MOTION}</style>"
    title = f"Turbo Tokens by commits.sh. Sample daily report of {TOTAL:,} tokens across Claude Code and Codex."
    if mobile:
        name = logotype(32, 87, 619)
        figures = counter(43, 239, 1.75, still)
        caption = '<text x="38" y="333" font-size="22" letter-spacing="2">TOKENS · SAMPLE</text>'
    else:
        name = logotype(60, 119, 730)
        figures = counter(71, 247, 1.1, still or social)
        caption = '<text x="271" y="274" font-size="23">tokens</text><path d="M380 255v20" stroke="#57766c"/><text x="406" y="274" font-size="19" letter-spacing="2">SAMPLE RUN</text>'
    return f"""<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="{w}" height="{h}" viewBox="0 0 {w} {h}">
<title>{title}</title>
{styles}
<defs>
{PAINT}
{blades()}
<linearGradient id="ink"><stop offset=".38" stop-color="#000"/><stop offset=".68" stop-color="#fff"/></linearGradient>
<mask id="fade" maskUnits="userSpaceOnUse" x="0" y="0" width="{w}" height="{h}">
<rect width="{w}" height="{h}" fill="url(#ink)"/>
</mask>
<clipPath id="window"><rect x="-33" y="-4" width="225" height="40"/></clipPath>
</defs>
<rect width="{w}" height="{h}" fill="#030807"/>
{streaks(x, y, 265 if mobile else h)}
{rotor(x, y, zoom)}

<g transform="translate({36 if mobile else 64} {42 if mobile else offset+59}) skewX(-16)" fill="#64ffb3">
<path d="M0 0H11V20H0Z" opacity=".32"/><path d="M16 0H27V20H16Z" opacity=".66"/><path d="M32 0H43V20H32Z"/>
</g>
<g transform="translate(0 {offset})" font-family="{font}" fill="#b1c8c0">
<text x="{94 if mobile else 124}" y="{61 if mobile else 78}" font-size="{26 if mobile else 24}" font-weight="600">commits<tspan fill="#70ffbb">.sh</tspan></text>
{name}
{figures}
{caption}
</g>
</svg>
"""


if __name__ == "__main__":
    (ASSETS / "hero.svg").write_text(banner())
    (ASSETS / "hero-mobile.svg").write_text(banner(mobile=True))
    # Match reduced motion in the surrounding picture element. Some browsers
    # always expose a reduced preference *inside* a third-party SVG image.
    (ASSETS / "hero-still.svg").write_text(banner(still=True))
    (ASSETS / "hero-mobile-still.svg").write_text(banner(still=True, mobile=True))
    (ASSETS / "social-card.svg").write_text(banner(social=True))
