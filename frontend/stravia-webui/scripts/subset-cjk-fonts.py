#!/usr/bin/env python3
"""
从狮尾黑体（Swei Gothic CJK SC, SIL OFL 1.1）生成 Stravia WebUI 内嵌中文子集 WOFF2。

字符集范围（仅 CJK 与中文标点，不含 ASCII，确保拉丁与数字始终由 Sora / Instrument Sans / Spline Sans Mono 渲染）：
- GB2312 一级常用汉字（0xB0A1-0xD7F9，3,755 字）
- frontend/stravia-webui/messages/zh-CN.json 中出现的全部非 ASCII 汉字与中文标点
- 常用中文排版标点符号

运行方式（零仓库污染）：
  uv run --no-project --with fonttools --with brotli python3 frontend/stravia-webui/scripts/subset-cjk-fonts.py \
    --source-dir /path/to/swei-gothic-sc-ttf
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
import tempfile
import urllib.request
from pathlib import Path

from fontTools.ttLib import TTFont

REPO_ROOT = Path(__file__).resolve().parents[3]
WEBUI_DIR = REPO_ROOT / "frontend" / "stravia-webui"
MESSAGES_ZH = WEBUI_DIR / "messages" / "zh-CN.json"
OUT_DIR = WEBUI_DIR / "src" / "assets" / "fonts"

UPSTREAM_BASE_URL = (
    "https://raw.githubusercontent.com/max32002/swei-gothic/2.143/CJK%20SC"
)

WEIGHT_MAP = [
    ("400", "SweiGothicCJKsc-Regular.ttf", "Regular"),
    ("500", "SweiGothicCJKsc-Medium.ttf", "Medium"),
    ("600", "SweiGothicCJKsc-Bold.ttf", "Bold"),
]

COMMON_CJK_PUNCTUATION = (
    "，。、；：！？“”‘’（）【】《》—…·「」『』／￥～　"
    "、。〃々〆〇〈〉《》「」『』【】〒〓〔〕〖〗〘〙〚〛〜〝〞〟"
    "！＂＃＄％＆＇（）＊＋，－．／：；＜＝＞？＠［＼］＾＿｀｛｜｝～"
    "×÷±°℃‰§№→←↑↓•·—–"
)

FAMILY_NAME = "Stravia Sans SC"


def collect_cjk_charset() -> str:
    chars: set[str] = set()

    # GB2312 一级常用简体汉字（3,755 字）
    for b1 in range(0xB0, 0xD8):
        for b2 in range(0xA1, 0xFF):
            if b1 == 0xD7 and b2 > 0xF9:
                break
            try:
                chars.add(bytes([b1, b2]).decode("gb2312"))
            except UnicodeDecodeError:
                pass

    # 项目 i18n 中文文案中出现的所有非 ASCII 字符
    with MESSAGES_ZH.open(encoding="utf-8") as fh:
        catalog = json.load(fh)
    for value in catalog.values():
        for ch in str(value):
            if ord(ch) > 0x7F:
                chars.add(ch)

    for ch in COMMON_CJK_PUNCTUATION:
        if ord(ch) > 0x7F:
            chars.add(ch)

    return "".join(sorted(chars))


def ensure_source_file(source_dir: Path, filename: str) -> Path:
    local = source_dir / filename
    if local.exists() and local.stat().st_size > 0:
        return local
    source_dir.mkdir(parents=True, exist_ok=True)
    url = f"{UPSTREAM_BASE_URL}/{filename}"
    print(f"Downloading {url} -> {local}")
    req = urllib.request.Request(url, headers={"User-Agent": "stravia-font-subsetter"})
    with urllib.request.urlopen(req, timeout=120) as resp, local.open("wb") as out:
        while chunk := resp.read(256 * 1024):
            out.write(chunk)
    return local


def rename_subset_family(woff2_path: Path, subfamily: str) -> None:
    """按 SIL OFL 1.1 要求，修改子集字体内部族名以避免占用原字体 Reserved Font Name。"""
    font = TTFont(str(woff2_path))
    name_table = font["name"]
    full_name = f"{FAMILY_NAME} {subfamily}"
    ps_name = f"StraviaSansSC-{subfamily}"
    updates = {
        1: FAMILY_NAME,
        2: subfamily,
        4: full_name,
        6: ps_name,
        16: FAMILY_NAME,
        17: subfamily,
    }
    for name_id, value in updates.items():
        name_table.setName(value, name_id, 3, 1, 0x0409)
        name_table.setName(value, name_id, 1, 0, 0)
    font.flavor = "woff2"
    font.save(str(woff2_path))
    font.close()


def format_unicode_ranges(charset: str) -> str:
    codepoints = sorted({ord(ch) for ch in charset})
    ranges: list[tuple[int, int]] = []
    for cp in codepoints:
        if not ranges or cp > ranges[-1][1] + 1:
            ranges.append((cp, cp))
        else:
            ranges[-1] = (ranges[-1][0], cp)
    parts = [
        f"U+{start:04X}" if start == end else f"U+{start:04X}-{end:04X}"
        for start, end in ranges
    ]
    return ", ".join(parts)


def main() -> int:
    parser = argparse.ArgumentParser(description="Subset Swei Gothic CJK SC for Stravia WebUI.")
    parser.add_argument(
        "--source-dir",
        type=Path,
        default=Path(tempfile.gettempdir()) / "swei-gothic-sc-sources",
        help="Directory containing SweiGothicCJKsc-{Regular,Medium,Bold}.ttf (auto-downloads if absent).",
    )
    args = parser.parse_args()

    charset = collect_cjk_charset()
    OUT_DIR.mkdir(parents=True, exist_ok=True)

    with tempfile.NamedTemporaryFile("w", encoding="utf-8", suffix=".txt", delete=False) as tf:
        tf.write(charset)
        charset_file = Path(tf.name)

    try:
        for weight, filename, subfamily in WEIGHT_MAP:
            src = ensure_source_file(args.source_dir, filename)
            out_path = OUT_DIR / f"swei-gothic-sc-{weight}.woff2"
            subprocess.run(
                [
                    sys.executable,
                    "-m",
                    "fontTools.subset",
                    str(src),
                    f"--text-file={charset_file}",
                    "--flavor=woff2",
                    "--layout-features=*",
                    "--no-hinting",
                    "--desubroutinize",
                    f"--output-file={out_path}",
                ],
                check=True,
            )
            rename_subset_family(out_path, subfamily)
            size_kb = out_path.stat().st_size / 1024
            print(f"Generated {out_path.relative_to(REPO_ROOT)} ({size_kb:.1f} KB)")
    finally:
        charset_file.unlink(missing_ok=True)

    print(f"Total unique non-ASCII chars: {len(charset)}")
    print("Suggested coarse unicode-range: U+2000-206F, U+2190-21FF, U+3000-303F, U+4E00-9FFF, U+FF00-FFEF")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
