#!/usr/bin/env python3
"""Render the README demo GIF from a documented Raspberry Pi CLI run.

The underlying run is real (Raspberry Pi 3 Model B, armv7, Raspbian,
2026-12-05): the question "How is the state of the system?" led to three shell
tool calls, the answer "System looks healthy …", 4.0 s and $0.001257.
Only the terminal presentation is reconstructed; this is not a phone capture.
"""
from PIL import Image, ImageDraw, ImageFont
import os

OUT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "assets")
os.makedirs(OUT, exist_ok=True)
W, H = 960, 540
BG = (7, 9, 15)
PANEL = (12, 17, 30)
LINE = (38, 51, 82)
FG = (226, 232, 246)
MUTED = (139, 155, 190)
BLUE = (124, 156, 255)
GREEN = (78, 224, 192)
WARM = (255, 190, 110)
MONO = "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf"
BOLD = "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf"
SANS = "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"
font = ImageFont.truetype(MONO, 22)
small = ImageFont.truetype(MONO, 17)
tiny = ImageFont.truetype(SANS, 15)
title_font = ImageFont.truetype(BOLD, 20)

ASK = "How is the state of the system?"
TOOL = "⚙  bash  ·  uptime; free -h; df -h"
REPLY = [
    "System looks healthy — Raspberry Pi, armv7",
    "load 0.12 · 94% idle · 43.5 °C · 740 MiB free",
    "0 failed units — nothing needs attention",
]
FOOT = [
    "openrouter · deepseek/deepseek-v4.1-flash",
    "host raspberrypi · 4.0 s · 3 tool calls",
    "turn cost  $0.001257",
]


def base():
    im = Image.new("RGB", (W, H), BG)
    d = ImageDraw.Draw(im)
    d.rounded_rectangle((24, 22, W - 24, H - 22), 18, fill=PANEL, outline=LINE, width=2)
    d.rounded_rectangle((24, 22, W - 24, 72), 18, fill=(18, 25, 44))
    d.rectangle((24, 52, W - 24, 72), fill=(18, 25, 44))
    for i, c in enumerate(((255, 95, 86), (255, 189, 46), (39, 201, 63))):
        d.ellipse((48 + i * 25, 41, 60 + i * 25, 53), fill=c)
    d.text((142, 37), "Telegram · your private Thegan chat", font=small, fill=MUTED)
    d.text((48, 94), "Raspberry Pi · armv7 · 2.2 MB static binary", font=tiny, fill=MUTED)
    return im, d


def bubble(d, box, lines, fill, outline=None, color=FG, f=font, gap=8):
    d.rounded_rectangle(box, 14, fill=fill, outline=outline, width=2 if outline else 1)
    x, y = box[0] + 18, box[1] + 13
    for line in lines:
        d.text((x, y), line, font=f, fill=color)
        y += f.size + gap


def render(step):
    im, d = base()
    # User request, styled as an outgoing Telegram message.
    bubble(d, (350, 124, 910, 184), [ASK], (32, 63, 105), color=(239, 245, 255))
    if step >= 1:
        d.text((56, 206), "thegan", font=small, fill=BLUE)
        d.text((128, 206), "is working …", font=small, fill=MUTED)
    if step >= 2:
        bubble(d, (52, 236, 910, 286), [TOOL], (18, 25, 43), outline=(45, 61, 98), color=WARM, f=small)
    if step >= 3:
        bubble(d, (52, 306, 910, 416), REPLY, (15, 35, 43), outline=(37, 92, 88), color=GREEN)
    if step >= 4:
        y = 434
        for i, line in enumerate(FOOT):
            d.text((58, y), line, font=small, fill=GREEN if i == 2 else MUTED)
            y += 24
    d.text((48, H - 40), "reconstructed from a real end-to-end run", font=tiny, fill=(103, 118, 154))
    return im


# Hold the important states long enough to read on a small GitHub card.
steps = [0, 0, 0, 1, 1, 1, 2, 2, 2, 3, 3, 3, 4, 4, 4, 4, 4, 4, 4, 4]
frames = [render(s) for s in steps]
frames[0].save(
    os.path.join(OUT, "demo.gif"),
    save_all=True,
    append_images=frames[1:],
    duration=[650, 650, 650, 450, 450, 450, 550, 550, 550, 650, 650, 650] + [900] * 8,
    loop=0,
    optimize=True,
    disposal=2,
)
print("wrote", os.path.join(OUT, "demo.gif"), os.path.getsize(os.path.join(OUT, "demo.gif")), "bytes")

# The website is served through API Gateway, whose catch-all route treats
# non-PNG binaries as UTF-8 and corrupts GIF bytes. Keep the GIF for GitHub's
# raw file host, and ship an animated SVG for the website: SVG is text and
# passes through the proxy safely. CSS animation runs inside an <img>.
def svg_text(x, y, text, cls="body", fill=None):
    import html
    extra = f' fill="{fill}"' if fill else ""
    return f'<text x="{x}" y="{y}" class="{cls}"{extra}>{html.escape(text)}</text>'

parts = [f'''<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{H}" viewBox="0 0 {W} {H}" role="img" aria-labelledby="title desc">
<title id="title">Thegan on a Raspberry Pi</title>
<desc id="desc">A Telegram question about the system state runs three shell tool calls on the Pi and returns a health summary with the turn cost. Reconstructed from a real run.</desc>
<style>
  .body {{ font: 22px 'DejaVu Sans Mono', monospace; fill: #e2e8f6; }}
  .small {{ font: 17px 'DejaVu Sans Mono', monospace; fill: #8b9bbb; }}
  .tiny {{ font: 15px 'DejaVu Sans', sans-serif; fill: #67769a; }}
  .title {{ font: 20px 'DejaVu Sans', sans-serif; fill: #8b9bbb; }}
  .step {{ opacity: 0; animation-duration: 12s; animation-iteration-count: infinite; animation-timing-function: steps(1,end); }}
  .s1 {{ animation-name: s1; }} .s2 {{ animation-name: s2; }}
  .s3 {{ animation-name: s3; }} .s4 {{ animation-name: s4; }}
  @keyframes s1 {{ 0%,18% {{opacity:0}} 22%,100% {{opacity:1}} }}
  @keyframes s2 {{ 0%,34% {{opacity:0}} 38%,100% {{opacity:1}} }}
  @keyframes s3 {{ 0%,50% {{opacity:0}} 54%,100% {{opacity:1}} }}
  @keyframes s4 {{ 0%,64% {{opacity:0}} 68%,96% {{opacity:1}} 100% {{opacity:0}} }}
  @media (prefers-reduced-motion: reduce) {{ .step {{ animation: none; opacity: 1; }} }}
</style>
<rect width="{W}" height="{H}" rx="18" fill="#07090f"/>
<rect x="24" y="22" width="{W-48}" height="{H-44}" rx="18" fill="#0c111e" stroke="#263352" stroke-width="2"/>
<path d="M24 72 H{W-24} V40 Q{W-24} 22 {W-42} 22 H42 Q24 22 24 40 Z" fill="#12192c"/>
<circle cx="54" cy="47" r="6" fill="#ff5f56"/><circle cx="79" cy="47" r="6" fill="#ffbd2e"/><circle cx="104" cy="47" r="6" fill="#27c93f"/>
''',
svg_text(142, 54, "Telegram · your private Thegan chat", "title"),
svg_text(48, 112, "Raspberry Pi · armv7 · 2.2 MB static binary", "tiny"),
'''<rect x="350" y="124" width="560" height="60" rx="14" fill="#203f69"/>
''',
svg_text(368, 164, ASK, "body", "#eff5ff"),
'''<g class="step s1">''',
svg_text(56, 226, "thegan", "small", "#7c9cff"),
svg_text(128, 226, "is working …", "small"),
'''</g><g class="step s2"><rect x="52" y="236" width="858" height="50" rx="14" fill="#12192b" stroke="#2d3d62" stroke-width="2"/>
''',
svg_text(70, 270, TOOL, "small", "#ffbe6e"),
'''</g><g class="step s3"><rect x="52" y="306" width="858" height="110" rx="14" fill="#0f232b" stroke="#255c58" stroke-width="2"/>
''',
svg_text(70, 340, REPLY[0], "body", "#4ee0c0"),
svg_text(70, 370, REPLY[1], "body", "#4ee0c0"),
svg_text(70, 400, REPLY[2], "body", "#4ee0c0"),
'''</g><g class="step s4">''',
svg_text(58, 449, FOOT[0], "small"),
svg_text(58, 473, FOOT[1], "small"),
svg_text(58, 497, FOOT[2], "small", "#4ee0c0"),
'''</g>''',
svg_text(48, H - 25, "reconstructed from a real end-to-end run", "tiny"),
"</svg>\n",
]
svg = "".join(parts)
with open(os.path.join(OUT, "demo.svg"), "w", encoding="utf-8") as f:
    f.write(svg)
print("wrote", os.path.join(OUT, "demo.svg"), os.path.getsize(os.path.join(OUT, "demo.svg")), "bytes")
