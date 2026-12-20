#!/usr/bin/env python3
"""生成带水印内容的大型 PDF，用于 DocCraft 水印检测 / 过滤性能测试。

依赖：
    pip install reportlab

示例：
    # 默认：500 页，四种水印全开，每 7 页一张表格，每 10 页一张矢量图
    python gen_watermark_pdf.py --out watermarked_500p.pdf

    # 2000 页压力测试，只放斜向 + 平铺水印
    python gen_watermark_pdf.py --pages 2000 --watermarks diagonal,tiled --out big_2000p.pdf

水印类型（--watermarks 可任意组合，所有水印叠加在每一页上）：
    diagonal  45° / 30° 斜向浅灰大字      —— 命中规则 R1（斜向）
    tiled     横排浅灰大字网格、每页同位  —— 命中规则 R2（重复 + 锚定 + 浅色）
    stamp     旋转 90° / 180° 的浅灰大字  —— 命中规则 R3（竖排/倒置 + 超大 + 浅色 + 重复）
    keyword   正常字号深色水平文字        —— 只命中规则 R0：需在设置里把
              “版权所有” 或 “版权所有 翻印必究” 加入水印关键词才会被过滤，
              用来验证关键词兜底，同时确认默认规则不会误删它

正文为中文 + 英文混排（STSong-Light CID 字体，可被 pdf-inspector 提取），
包含标题、段落、表格页（单元格里也嵌入了水印文字，用于测试文本级剥离）和
简单矢量图，便于同时压测整份文档的解析与水印过滤耗时。
"""

from __future__ import annotations

import argparse
import random
import sys
import time
from pathlib import Path

from reportlab.lib.pagesizes import A4
from reportlab.lib.styles import ParagraphStyle
from reportlab.lib.units import mm
from reportlab.pdfbase import pdfmetrics
from reportlab.pdfbase.cidfonts import UnicodeCIDFont
from reportlab.pdfbase.ttfonts import TTFont
from reportlab.pdfgen import canvas
from reportlab.platypus import Paragraph, Table, TableStyle

# --- 版式常量 -------------------------------------------------------------

PAGE_W, PAGE_H = A4
MARGIN_X = 18 * mm
MARGIN_TOP = 20 * mm
MARGIN_BOTTOM = 18 * mm

# 注册后的中文字体名，由 register_fonts() 动态设置。
BODY_FONT = "DocCraftCJK"
BODY_SIZE = 10.5
BODY_LEADING = 16.5
HEADING_SIZE = 14.5

# 优先使用系统自带的中文 TrueType 字体（内嵌子集并写入 ToUnicode，
# pdf-inspector / pdf.js 能正确提取中文）；找不到时才退回 reportlab 的
# STSong-Light CID 字体（字形正常，但部分提取器只能得到 U+FFFD）。
# 每一项为 (字体路径, ttc 子字体序号)。
FONT_CANDIDATES: list[tuple[str, int]] = [
    # Windows
    (r"C:\Windows\Fonts\simhei.ttf", 0),
    (r"C:\Windows\Fonts\simfang.ttf", 0),
    (r"C:\Windows\Fonts\simkai.ttf", 0),
    (r"C:\Windows\Fonts\msyh.ttc", 0),
    (r"C:\Windows\Fonts\simsun.ttc", 0),
    (r"C:\Windows\Fonts\STSONG.TTF", 0),
    (r"C:\Windows\Fonts\Deng.ttf", 0),
    # macOS
    ("/System/Library/Fonts/STHeiti Medium.ttc", 0),
    ("/System/Library/Fonts/PingFang.ttc", 0),
    ("/System/Library/Fonts/Supplemental/Songti.ttc", 0),
    # Linux
    ("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc", 0),
    ("/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc", 0),
    ("/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc", 0),
    ("/usr/share/fonts/truetype/wqy/wqy-microhei.ttc", 0),
    ("/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf", 0),
]

WATERMARKS = ("diagonal", "tiled", "stamp", "keyword")

# 水印文字：normalize 去空白后分别是
#   内部资料严禁外传 / 试用版SAMPLE / CONFIDENTIAL / 仅供内部使用严禁复制 /
#   机密文件DRAFT / 版权所有翻印必究
DIAGONAL_TEXT = "内部资料 严禁外传"
DIAGONAL_TEXT_2 = "试用版 SAMPLE"
TILED_TEXT = "CONFIDENTIAL"
STAMP_TEXT = "仅供内部使用 严禁复制"
STAMP_TEXT_2 = "机密文件 DRAFT"
KEYWORD_TEXT = "版权所有 翻印必究"

# 浅灰填充色（Rec.601 亮度 ≥ 190 即被判定为 pale；0.78 → 约 199）
PALE = (0.78, 0.78, 0.78)
PALE_SOFT = (0.80, 0.80, 0.80)
PALE_TILE = (0.82, 0.82, 0.82)
DARK = (0.25, 0.25, 0.25)

CHAPTERS = [
    "数据治理与文档资产",
    "财务报告附注与合并明细",
    "技术架构与接口规范",
    "年度运营分析与审计记录",
    "供应链与采购合同台账",
]

TOPICS = [
    "年度汇总", "季度明细", "区域拆分", "成本核算", "风险评估",
    "系统巡检", "版本变更", "预算执行", "库存盘点", "客户对账",
]


def register_fonts(font_override: str | None = None) -> None:
    """注册中文字体：优先嵌入系统 TTF/TTC，找不到时退回 STSong-Light。"""
    global BODY_FONT

    candidates: list[tuple[str, int]] = []
    if font_override:
        # 支持 --font path/to/font.ttf 或 path/to/font.ttc:1
        path_part, _, index_part = font_override.partition(":")
        candidates.append((path_part, int(index_part) if index_part else 0))
    candidates.extend(FONT_CANDIDATES)

    for path, subfont_index in candidates:
        if not Path(path).is_file():
            continue
        try:
            if subfont_index:
                font = TTFont(BODY_FONT, path, subfontIndex=subfont_index)
            else:
                font = TTFont(BODY_FONT, path)
            pdfmetrics.registerFont(font)
            print(f"font: {path} (subfont {subfont_index}) -> {BODY_FONT}")
            return
        except Exception as e:  # 字体文件不兼容时尝试下一个
            print(f"[warn] cannot use font {path}: {e}", file=sys.stderr)

    print(
        "[warn] no CJK TrueType font found; falling back to STSong-Light "
        "(visual output is fine, but text extraction may yield U+FFFD). "
        "Use --font to pass a .ttf/.ttc explicitly.",
        file=sys.stderr,
    )
    BODY_FONT = "STSong-Light"
    pdfmetrics.registerFont(UnicodeCIDFont(BODY_FONT))


# --- 正文内容 -------------------------------------------------------------


def _make_sentence(rng: random.Random, page: int) -> str:
    tpl = rng.randrange(4)
    n = rng.randint(12, 980)
    m = rng.randint(3, 48)
    ms = rng.randint(85, 960)
    q = rng.randint(1, 4)
    if tpl == 0:
        return (
            f"第 {page} 页的记录显示，{rng.choice(TOPICS)}环节共处理文档 {n} 份，"
            f"其中含表格文档 {m} 份，平均解析耗时 {ms} 毫秒。"
        )
    if tpl == 1:
        return (
            f"本页用于检验大型 PDF 的提取稳定性：第 {q} 季度累计归档 {n} 条记录，"
            f"抽取正文字体、位置、颜色与旋转角度等元数据供后续分析。"
        )
    if tpl == 2:
        return (
            f"The extraction pipeline inspected page {page} and reported {n} "
            f"positioned text items across {m} columns with a median font size "
            f"near {BODY_SIZE} pt."
        )
    return (
        f"在复核过程中，审计人员抽查了 {m} 份凭证并对 {n} 行明细重新计算，"
        f"差异率为 0.{rng.randint(1, 9)}%，相关说明已附在本节末尾。"
    )


def make_paragraph(rng: random.Random, page: int) -> str:
    return "".join(_make_sentence(rng, page) for _ in range(rng.randint(2, 4)))


def wrap_text(text: str, font: str, size: float, max_width: float) -> list[str]:
    """按渲染宽度逐字折行（中文无空格，英文按字符折行即可）。"""
    lines: list[str] = []
    cur = ""
    cur_w = 0.0
    for ch in text:
        w = pdfmetrics.stringWidth(ch, font, size) or size
        if cur and cur_w + w > max_width:
            lines.append(cur)
            cur = ""
            cur_w = 0.0
        cur += ch
        cur_w += w
    if cur:
        lines.append(cur)
    return lines


def draw_text_page(
    c: canvas.Canvas,
    rng: random.Random,
    page: int,
    total: int,
    paragraphs: int,
) -> None:
    c.setFillColorRGB(0.12, 0.12, 0.12)
    chapter = CHAPTERS[(page - 1) // 12 % len(CHAPTERS)]
    topic = TOPICS[(page - 1) % len(TOPICS)]
    c.setFont(BODY_FONT, HEADING_SIZE)
    c.drawString(MARGIN_X, PAGE_H - MARGIN_TOP, f"{chapter} · 第 {page} 节 {topic}")

    y = PAGE_H - MARGIN_TOP - 26
    bottom = MARGIN_BOTTOM
    for _ in range(paragraphs):
        para = make_paragraph(rng, page)
        for line in wrap_text(para, BODY_FONT, BODY_SIZE, PAGE_W - 2 * MARGIN_X):
            if y < bottom + 30:
                break
            c.setFont(BODY_FONT, BODY_SIZE)
            c.setFillColorRGB(0.12, 0.12, 0.12)
            c.drawString(MARGIN_X, y, line)
            y -= BODY_LEADING
        y -= 5  # 段间距


def draw_table_page(
    c: canvas.Canvas,
    page: int,
    table_index: int,
) -> None:
    c.setFillColorRGB(0.12, 0.12, 0.12)
    c.setFont(BODY_FONT, HEADING_SIZE)
    c.drawString(
        MARGIN_X,
        PAGE_H - MARGIN_TOP,
        f"附表 {table_index} · 第 {page} 页明细统计",
    )

    intro = (
        f"下表汇总第 {page} 页涉及的 {random.randint(4, 30)} 类条目，"
        "金额单位为人民币元；其中一行嵌入了水印文字，用于验证表格页的文本级剥离。"
    )
    style = ParagraphStyle(
        "intro",
        fontName=BODY_FONT,
        fontSize=BODY_SIZE,
        leading=BODY_LEADING,
    )
    para = Paragraph(intro, style)
    w, h = para.wrap(PAGE_W - 2 * MARGIN_X, 80)
    top_y = PAGE_H - MARGIN_TOP - 26
    para.drawOn(c, MARGIN_X, top_y - h)

    header = ["序号", "项目名称", "数量", "单价(元)", "金额(元)", "备注"]
    data: list[list[str]] = [header]
    for i in range(1, 9):
        qty = 3 + (page + i) % 17
        price = 120 + ((page * 7 + i * 31) % 880)
        data.append(
            [
                str(i),
                f"{TOPICS[(page + i) % len(TOPICS)]}-{page:04d}-{i:02d}",
                str(qty),
                f"{price:,}",
                f"{qty * price:,}",
                "已核对" if i % 2 else "待复核",
            ]
        )
    # 嵌入与斜向水印相同的文字，测试 strip_markdown 对表格单元格的剥离。
    data.append(["9", DIAGONAL_TEXT, "1", "-", "-", "水印样例"])

    col_widths = [34, 125, 46, 76, 84, 126]
    table = Table(data, colWidths=col_widths, repeatRows=1)
    table.setStyle(
        TableStyle(
            [
                ("FONTNAME", (0, 0), (-1, -1), BODY_FONT),
                ("FONTSIZE", (0, 0), (-1, -1), 8.5),
                ("TEXTCOLOR", (0, 0), (-1, -1), (0.12, 0.12, 0.12)),
                ("BACKGROUND", (0, 0), (-1, 0), (0.90, 0.90, 0.90)),
                ("GRID", (0, 0), (-1, -1), 0.4, (0.55, 0.55, 0.55)),
                ("ALIGN", (0, 0), (-1, -1), "LEFT"),
                ("VALIGN", (0, 0), (-1, -1), "MIDDLE"),
                ("LEFTPADDING", (0, 0), (-1, -1), 3),
                ("RIGHTPADDING", (0, 0), (-1, -1), 3),
                ("TOPPADDING", (0, 0), (-1, -1), 3),
                ("BOTTOMPADDING", (0, 0), (-1, -1), 3),
            ]
        )
    )
    tw, th = table.wrap(PAGE_W - 2 * MARGIN_X, 420)
    table.drawOn(c, MARGIN_X, top_y - h - 14 - th)

    note_y = top_y - h - 14 - th - 22
    c.setFont(BODY_FONT, BODY_SIZE)
    c.setFillColorRGB(0.12, 0.12, 0.12)
    c.drawString(
        MARGIN_X,
        note_y,
        f"注：本表由测试脚本自动生成，页码 {page}，共 10 行 6 列，行宽 {tw:.0f} pt。",
    )


def draw_figure(c: canvas.Canvas, page: int, figure_index: int) -> None:
    """在文字页下方补一张简单矢量柱状图，增加页面内容复杂度。"""
    x0 = MARGIN_X + 8
    y0 = MARGIN_BOTTOM + 46
    w = PAGE_W - 2 * MARGIN_X - 16
    h = 150

    c.saveState()
    c.setStrokeColorRGB(0.55, 0.55, 0.55)
    c.setLineWidth(0.6)
    c.rect(x0, y0, w, h)
    c.setFillColorRGB(0.12, 0.12, 0.12)
    c.setFont(BODY_FONT, 9.5)
    c.drawString(x0 + 6, y0 + h - 14, f"图 {figure_index} · 第 {page} 页抽样指标")

    bars = 7
    gap = 10
    bar_w = (w - gap * (bars + 1)) / bars
    for i in range(bars):
        frac = 0.25 + ((page * 13 + i * 29) % 65) / 100.0
        bh = (h - 48) * frac
        bx = x0 + gap + i * (bar_w + gap)
        c.setFillColorRGB(0.62, 0.66, 0.72)
        c.rect(bx, y0 + 18, bar_w, bh, stroke=0, fill=1)
        c.setFillColorRGB(0.12, 0.12, 0.12)
        c.setFont(BODY_FONT, 7.5)
        c.drawCentredString(bx + bar_w / 2, y0 + 6, f"Q{i + 1}")
    c.restoreState()


# --- 水印绘制 -------------------------------------------------------------


def draw_rotated_centered(
    c: canvas.Canvas,
    x: float,
    y: float,
    text: str,
    font: str,
    size: float,
    angle: float,
    color: tuple[float, float, float],
) -> None:
    c.saveState()
    c.translate(x, y)
    c.rotate(angle)
    c.setFillColorRGB(*color)
    c.setFont(font, size)
    c.drawCentredString(0, -size * 0.35, text)
    c.restoreState()


def draw_diagonal(c: canvas.Canvas) -> None:
    # 45° 居中主水印（浅灰 + 大字 + 斜向 → R1）
    draw_rotated_centered(
        c, PAGE_W * 0.5, PAGE_H * 0.52, DIAGONAL_TEXT, BODY_FONT, 48, 45, PALE
    )
    # 30° 右下角副水印（浅灰 + 斜向 → R1）
    draw_rotated_centered(
        c, PAGE_W * 0.72, PAGE_H * 0.2, DIAGONAL_TEXT_2, BODY_FONT, 32, 30, PALE_SOFT
    )


def draw_tiled(c: canvas.Canvas) -> None:
    # 3 列 × 5 行平铺，每页坐标完全一致（重复 + 锚定 + 浅色 + 超大 → R2）
    cols, rows = 3, 5
    c.saveState()
    c.setFillColorRGB(*PALE_TILE)
    c.setFont("Helvetica", 27)
    for r in range(rows):
        for col in range(cols):
            x = PAGE_W * (0.19 + 0.31 * col)
            y = PAGE_H * (0.12 + 0.185 * r)
            c.drawCentredString(x, y, TILED_TEXT)
    c.restoreState()


def draw_stamp(c: canvas.Canvas) -> None:
    # 90° 竖排右侧印章（超大 + 浅色 + 重复 + 竖排 → R3）
    draw_rotated_centered(
        c, PAGE_W - 13 * mm, PAGE_H * 0.48, STAMP_TEXT, BODY_FONT, 46, 90, PALE_SOFT
    )
    # 180° 倒置顶部印章（超大 + 浅色 + 重复 + 倒置 → R3）
    draw_rotated_centered(
        c, PAGE_W * 0.5, 24 * mm, STAMP_TEXT_2, BODY_FONT, 44, 180, PALE_TILE
    )


def draw_keyword(c: canvas.Canvas) -> None:
    # 水平、正常字号、深色：默认规则不命中；只有加入水印关键词才走 R0 删除
    c.saveState()
    c.setFillColorRGB(*DARK)
    c.setFont(BODY_FONT, 12.5)
    c.drawCentredString(PAGE_W * 0.5, PAGE_H * 0.44, KEYWORD_TEXT)
    c.restoreState()


WATERMARK_PAINTERS = {
    "diagonal": draw_diagonal,
    "tiled": draw_tiled,
    "stamp": draw_stamp,
    "keyword": draw_keyword,
}


# --- 主流程 ---------------------------------------------------------------


def parse_watermarks(raw: str) -> list[str]:
    items = [x.strip().lower() for x in raw.split(",") if x.strip()]
    if not items or items == ["none"]:
        return []
    if "all" in items:
        return list(WATERMARKS)
    unknown = [x for x in items if x not in WATERMARKS]
    if unknown:
        raise argparse.ArgumentTypeError(
            f"unknown watermark type(s): {', '.join(unknown)} "
            f"(choose from {', '.join(WATERMARKS)})"
        )
    # 去重并保持稳定顺序
    return [w for w in WATERMARKS if w in items]


def build_arg_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        description="生成带水印内容的大型 PDF，用于 DocCraft 水印检测/过滤性能测试。",
        formatter_class=argparse.ArgumentDefaultsHelpFormatter,
    )
    p.add_argument("--out", default="watermarked_large.pdf", help="输出 PDF 路径")
    p.add_argument("--pages", type=int, default=500, help="总页数")
    p.add_argument(
        "--watermarks",
        default="all",
        help="逗号分隔的水印类型：diagonal,tiled,stamp,keyword；all = 全部，none = 不加水印",
    )
    p.add_argument(
        "--table-every",
        type=int,
        default=7,
        help="每 N 页生成一张表格页（0 = 不生成）",
    )
    p.add_argument(
        "--figure-every",
        type=int,
        default=10,
        help="每 N 页在文字页底部加一张矢量柱状图（0 = 不生成）",
    )
    p.add_argument(
        "--paragraphs",
        type=int,
        default=5,
        help="每个文字页的正文段落数（越多单页文本项越多）",
    )
    p.add_argument("--seed", type=int, default=42, help="随机种子（保证可复现）")
    p.add_argument(
        "--title",
        default="DocCraft 水印检测性能测试文档",
        help="PDF 元数据标题",
    )
    p.add_argument(
        "--font",
        default=None,
        help="中文字体文件（.ttf/.ttc，可写 path.ttc:1 指定子字体）；默认自动查找系统字体",
    )
    return p


def main(argv: list[str] | None = None) -> int:
    parser = build_arg_parser()
    args = parser.parse_args(argv)
    if args.pages < 1:
        parser.error("--pages must be >= 1")

    try:
        waters = parse_watermarks(args.watermarks)
    except argparse.ArgumentTypeError as e:
        parser.error(str(e))

    try:
        register_fonts(args.font)
    except Exception as e:  # pragma: no cover - 环境缺字体时给出明确提示
        print(f"[error] failed to register CJK font: {e}", file=sys.stderr)
        return 1

    out = Path(args.out).expanduser().resolve()
    out.parent.mkdir(parents=True, exist_ok=True)

    rng = random.Random(args.seed)
    started = time.perf_counter()
    progress_step = max(1, args.pages // 10)

    c = canvas.Canvas(str(out), pagesize=A4, pageCompression=1)
    c.setTitle(args.title)
    c.setAuthor("DocCraft test generator")
    c.setSubject(
        f"{args.pages} pages, watermarks={','.join(waters) or 'none'}, seed={args.seed}"
    )

    table_pages = 0
    figure_pages = 0
    table_idx = 0
    figure_idx = 0

    for page in range(1, args.pages + 1):
        # 页眉（每页唯一文本，避免被当成重复水印）
        c.setFillColorRGB(0.45, 0.45, 0.45)
        c.setFont(BODY_FONT, 8.5)
        c.drawString(
            MARGIN_X,
            PAGE_H - 12 * mm,
            f"DocCraft 水印性能测试文档 · 第 {page} 页 / 共 {args.pages} 页",
        )

        is_table = args.table_every > 0 and page % args.table_every == 0
        if is_table:
            table_idx += 1
            table_pages += 1
            draw_table_page(c, page, table_idx)
        else:
            draw_text_page(c, rng, page, args.pages, args.paragraphs)
            if args.figure_every > 0 and page % args.figure_every == 0:
                figure_idx += 1
                figure_pages += 1
                draw_figure(c, page, figure_idx)

        for name in waters:
            WATERMARK_PAINTERS[name](c)

        c.showPage()

        if page % progress_step == 0 or page == args.pages:
            print(f"  generated {page}/{args.pages} pages ...", flush=True)

    c.save()
    elapsed = time.perf_counter() - started
    size_mb = out.stat().st_size / (1024 * 1024)
    print(
        f"done: {out}\n"
        f"  pages={args.pages}  tables={table_pages}  figures={figure_pages}\n"
        f"  watermarks={','.join(waters) or 'none'}\n"
        f"  size={size_mb:.2f} MB  elapsed={elapsed:.2f}s"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())