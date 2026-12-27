#!/usr/bin/env python3
"""重新绘制默认应用图标 crates/desktop/assets/app-icon.png（1024×1024）。

打包脚本 build-app.sh 只读取那张 PNG，并不调用本脚本；想换图标，直接替换 PNG 即可。
本脚本只在想微调默认图标的配色或图形时使用，需要 Pillow：
    python3 scripts/make-icon.py
"""
from pathlib import Path

from PIL import Image, ImageDraw, ImageFilter

SIZE = 1024
SS = 4  # 超采样倍数：按 4 倍尺寸绘制再缩小，边缘才平滑
OUT = Path(__file__).resolve().parent.parent / "crates/desktop/assets/app-icon.png"

# macOS 图标规范：1024 画布里图标本体占 824，四周留白给阴影
BODY = 824
MARGIN = (SIZE - BODY) // 2
RADIUS = 186

BG_TOP = (58, 63, 78)
BG_BOTTOM = (17, 19, 26)
LINE = (232, 235, 242)
HUB = (255, 255, 255)
# 三个被编排的 Agent
NODES = [(245, 166, 35), (52, 199, 120), (79, 140, 255)]

HUB_AT = (338, 512)
HUB_R = 78
NODE_X = 700
NODE_YS = [304, 512, 720]
NODE_R = 60
LINE_W = 34


def s(v):
    return int(round(v * SS))


def background_at(y):
    """渐变在高度 y 处的底色"""
    t = min(max((y - MARGIN) / (BODY - 1), 0), 1)
    return tuple(round(a + (b - a) * t) for a, b in zip(BG_TOP, BG_BOTTOM))


def bezier(p0, p1, p2, p3, steps=80):
    pts = []
    for i in range(steps + 1):
        t = i / steps
        u = 1 - t
        pts.append(tuple(
            u**3 * a + 3 * u * u * t * b + 3 * u * t * t * c + t**3 * d
            for a, b, c, d in zip(p0, p1, p2, p3)
        ))
    return pts


def main():
    big = SIZE * SS
    box = [s(MARGIN), s(MARGIN), s(MARGIN + BODY), s(MARGIN + BODY)]

    # 本体形状
    mask = Image.new("L", (big, big), 0)
    ImageDraw.Draw(mask).rounded_rectangle(box, radius=s(RADIUS), fill=255)

    # 竖直渐变底色
    gradient = Image.new("RGB", (1, BODY))
    for y in range(BODY):
        gradient.putpixel((0, y), background_at(MARGIN + y))
    body = Image.new("RGB", (big, big), BG_BOTTOM)
    body.paste(gradient.resize((s(BODY), s(BODY)), Image.BILINEAR), (s(MARGIN), s(MARGIN)))

    draw = ImageDraw.Draw(body)
    # 连线：从中枢向右分出三路，上下两路走 S 形
    for y in NODE_YS:
        mid = (HUB_AT[0] + NODE_X) / 2
        pts = bezier(HUB_AT, (mid, HUB_AT[1]), (mid, y), (NODE_X, y))
        draw.line([(s(px), s(py)) for px, py in pts], fill=LINE, width=s(LINE_W), joint="curve")

    def dot(cx, cy, r, fill):
        draw.ellipse([s(cx - r), s(cy - r), s(cx + r), s(cy + r)], fill=fill)

    for y, color in zip(NODE_YS, NODES):
        dot(NODE_X, y, NODE_R + 14, background_at(y))  # 节点外留一圈底色，和连线分开
        dot(NODE_X, y, NODE_R, color)
    dot(*HUB_AT, HUB_R + 14, background_at(HUB_AT[1]))
    dot(*HUB_AT, HUB_R, HUB)
    dot(*HUB_AT, HUB_R - 44, background_at(HUB_AT[1]))

    icon = Image.new("RGBA", (big, big), (0, 0, 0, 0))
    # 投影
    shadow = Image.new("L", (big, big), 0)
    ImageDraw.Draw(shadow).rounded_rectangle(
        [box[0], box[1] + s(14), box[2], box[3] + s(14)], radius=s(RADIUS), fill=110
    )
    shadow = shadow.filter(ImageFilter.GaussianBlur(s(18)))
    icon.paste((0, 0, 0, 255), (0, 0), shadow)
    icon.paste(body, (0, 0), mask)
    # 顶部一道很淡的高光描边，让深色图标在深色 Dock 上也有轮廓
    rim = Image.new("L", (big, big), 0)
    ImageDraw.Draw(rim).rounded_rectangle(box, radius=s(RADIUS), outline=46, width=s(3))
    icon.paste((255, 255, 255, 255), (0, 0), rim)

    OUT.parent.mkdir(parents=True, exist_ok=True)
    icon.resize((SIZE, SIZE), Image.LANCZOS).save(OUT)
    print(f"wrote {OUT}")


if __name__ == "__main__":
    main()
