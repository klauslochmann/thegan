#!/usr/bin/env python3
"""Render the README demo GIF from the documented OpenWrt router run.

The underlying run is real (Cudy/OpenWrt, aarch64, 2026-12-01): one shell
tool call, the answer "ROUTER-OK — hostname: OpenWrt", 1.8 s and $0.002646.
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


def base():
    im = Image.new("RGB", (W, H), BG)
    d = ImageDraw.Draw(im)
    d.rounded_rectangle((24, 22, W - 24, H - 22), 18, fill=PANEL, outline=LINE, width=2)
    d.rounded_rectangle((24, 22, W - 24, 72), 18, fill=(18, 25, 44))
    d.rectangle((24, 52, W - 24, 72), fill=(18, 25, 44))
    for i, c in enumerate(((255, 95, 86), (255, 189, 46), (39, 201, 63))):
        d.ellipse((48 + i * 25, 41, 60 + i * 25, 53), fill=c)
    d.text((142, 37), "Telegram · your private Thegan chat", font=small, fill=MUTED)
    d.text((48, 94), "OpenWrt router · aarch64 · 2.2 MB static binary", font=tiny, fill=MUTED)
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
    bubble(d, (350, 132, 910, 194), ["Run uname -n on the router."], (32, 63, 105), color=(239, 245, 255))
    if step >= 1:
        d.text((56, 224), "thegan", font=small, fill=BLUE)
        d.text((128, 224), "is working …", font=small, fill=MUTED)
    if step >= 2:
        bubble(d, (52, 258, 910, 310), ["⚙  bash  ·  uname -n"], (18, 25, 43), outline=(45, 61, 98), color=WARM, f=small)
    if step >= 3:
        bubble(d, (52, 332, 910, 390), ["ROUTER-OK — hostname: OpenWrt"], (15, 35, 43), outline=(37, 92, 88), color=GREEN)
    if step >= 4:
        lines = [
            "openrouter · deepseek/deepseek-v4.1-flash",
            "host OpenWrt · 1.8 s · 1 tool call",
            "turn cost  $0.002646",
        ]
        y = 416
        for i, line in enumerate(lines):
            d.text((58, y), line, font=small, fill=GREEN if i == 2 else MUTED)
            y += 25
    d.text((48, H - 43), "reconstructed from a real end-to-end run", font=tiny, fill=(103, 118, 154))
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
