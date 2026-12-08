#!/usr/bin/env python3
"""起草辅助（只读）：在原文层文件里按正则找命中，打印命中处上下文。

用法：python3 tools/eval/show_passage.py <相对工程根的源路径> <正则> [--width 700] [--max 2] [--skip N]
路径相对 ~/kb-storage/teams/916/projects/614（BASE 同款 expanduser 展开）。
"""
import argparse, os, re, sys

BASE = os.path.expanduser("~/kb-storage/teams/916/projects/614")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("path")
    ap.add_argument("pattern")
    ap.add_argument("--width", type=int, default=700)
    ap.add_argument("--max", type=int, default=2)
    ap.add_argument("--skip", type=int, default=0)
    a = ap.parse_args()
    text = open(os.path.join(BASE, a.path), encoding="utf-8", errors="replace").read()
    pat = re.compile(a.pattern, re.I)
    hits = [m for m in pat.finditer(text)]
    print(f"## {a.path}  命中 {len(hits)} 处（显示第 {a.skip + 1}–{a.skip + a.max} 处）")
    for i, m in enumerate(hits[a.skip:a.skip + a.max], a.skip + 1):
        s, e = max(0, m.start() - a.width // 3), min(len(text), m.start() + a.width)
        head = re.findall(r"^#{1,3} .*$", text[:m.start()], flags=re.M)
        print(f"--- #{i} @{m.start()}  H: {head[-1].strip('# ').strip() if head else '(无标题)'}")
        print(re.sub(r"[ \t]*\n[ \t]*", "\n", text[s:e]).strip())
    return 0 if hits else 1


if __name__ == "__main__":
    sys.exit(main())
