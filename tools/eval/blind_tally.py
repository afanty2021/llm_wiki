#!/usr/bin/env python3
"""盲审回收（只读、零 LLM）：把盲审席回传的评分对回 blind_key.json，算与机器判分的一致率、盲审口径下的两臂差。

盲审席只看得到盲审表（问题 / 参考要点 / 期望行为 / 评分规则 / 回答），看不到臂标记、被引资料与机器判定；
key（条目 → 题 / 臂 / 机器判定）只在这一步用。回收不过关（条目不全、评分不在五个之列）就不出汇总，
把问题清单退回盲审席补。

用法：python3 tools/eval/blind_tally.py <run_dir> <verdicts.json> --rater <评分员名字> [--compare <另一名评分员名字>]
  verdicts.json = 盲审席回传的那个数组原样落盘：[{"item": "A001", "score": "对", "reason": "…"}, …]
产物（run_dir 内）：blind_verdicts.<评分员>.json、blind_review.filled.<评分员>.md（填好的盲审表）、blind_result.<评分员>.md
"""
import argparse
import json
import os
import re
import sys
from collections import Counter

import numpy as np

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import common as c
import l2_pilot as L

# 盲审表头部的五个说法 → 判定枚举（「错」不在判分模型的别名表里，表上用的就是这一套）
LABELS = {"对": "correct", "部分对": "partial", "错": "wrong", "该答未答": "unanswered", "不该答却答": "should_have_refused"}
ZH = {v: k for k, v in LABELS.items()}
TYPE_ORDER = ["single_fact", "term_bridge", "cross_source", "locate", "conflict", "uncovered"]
ANCHOR = "\n评分：\n\n理由（可选）：\n"


def norm(score):
    """评分说法归一：整串与「分隔符前的头一个词」先按表上的五个说法对，再走判分模型的
    别名表——兜底用**头一个词**（12-08 评审 M-14：整串喂给别名表，带说明的中文同义说法如
    「部分正确：要点覆盖约一半」认不出，整批回收被退回补）。头词切分含空白 / 括号 / 冒号 /
    句读 / 破折号。"""
    if not isinstance(score, str):
        return None
    strip = lambda s: re.sub(r"[\s。．.，,!！\"'“”]+", "", s).lower()
    head = re.split(r"[\s（(:：。．,，!！—-]+", score.strip())[0]
    for cand in (strip(score), strip(head)):
        if cand in LABELS:
            return LABELS[cand]
        if cand in L.VERDICTS:
            return cand
    return L.norm_verdict(head)


def load_items(path):
    """读回传的数组；外面带 ```json 围栏或包在对象里也能读。返回 ({条目: …}, [问题…])。"""
    text = open(path, encoding="utf-8").read()
    try:
        obj = json.loads(text)
    except json.JSONDecodeError:
        obj = json.loads(text[text.index("["):text.rindex("]") + 1])
    if isinstance(obj, dict):
        obj = obj.get("items") or obj.get("verdicts")
    items, problems = {}, []
    for x in obj:
        bid = str(x.get("item", "")).strip()
        v = norm(x.get("score"))
        if not re.fullmatch(r"A\d{3}", bid):
            problems.append(f"条目号不合法：{x.get('item')!r}")
        elif bid in items:
            problems.append(f"{bid} 重复")
        elif v is None:
            problems.append(f"{bid} 评分不在五个之列：{x.get('score')!r}")
        else:
            items[bid] = {"score": x.get("score"), "verdict": v, "reason": str(x.get("reason") or "").strip()}
    return items, problems


def agreement(rows):
    """逐条一致数与 Cohen's κ（五个判定当无序类别）。"""
    n = len(rows)
    if not n:
        return 0, float("nan")
    same = sum(r["machine"] == r["blind"] for r in rows)
    m, b = Counter(r["machine"] for r in rows), Counter(r["blind"] for r in rows)
    pe = sum(m[k] * b[k] for k in L.VERDICTS) / (n * n)
    return same, float("nan") if pe >= 1 else (same / n - pe) / (1 - pe)


def cell(xs, k):
    """k = machine / blind：对/部分/错/该答未答/不该答却答 · 均分。"""
    if not xs:
        return "—"
    n = Counter(r[k] for r in xs)
    return "/".join(str(n[t]) for t in L.VERDICTS) + f" · 均分 {np.mean([L.SCORE.get(r[k], 0) for r in xs]):.2f}"


def fill_sheet(sheet, items):
    """把评分与理由填回盲审表的「评分：/ 理由（可选）：」；回答正文里万一出现同样的行，只填每条最后那处。"""
    parts = re.split(r"(?m)^(?=## A\d{3}$)", sheet)     # 只在条目标题前切，回答里的 # / ## 标题不受影响
    out = [parts[0]]
    for p in parts[1:]:
        bid, it = p[3:7], items.get(p[3:7])
        if it and ANCHOR in p:
            before, after = p.rsplit(ANCHOR, 1)
            p = (before + f"\n评分：{ZH[it['verdict']]}\n\n" + (f"理由：{it['reason']}" if it["reason"] else "理由（可选）：") + "\n" + after)
        out.append(p)
    return "".join(out)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("run")
    ap.add_argument("verdicts")
    ap.add_argument("--rater", default="r1", help="评分员名字，用在产物文件名里")
    ap.add_argument("--compare", help="另一名评分员的名字：报告末尾追加一段两名评分员之间的一致性")
    ap.add_argument("--note", default="", help="回收备注（如盲审席上下文或操作上的瑕疵），写进评分文件与报告抬头")
    a = ap.parse_args()
    key = c.load_json(os.path.join(a.run, "blind_key.json"))
    if not key:
        sys.exit(f"{a.run} 里没有 blind_key.json")
    items, problems = load_items(a.verdicts)
    problems += [f"缺 {m}" for m in sorted(set(key) - set(items))]
    problems += [f"多出 {e}（key 里没有这个条目）" for e in sorted(set(items) - set(key))]
    if problems:
        print("回收不过关，不出汇总：\n  " + "\n  ".join(problems))
        return 2

    tmap = {r["id"]: r["type"] for r in c.load_json(os.path.join(a.run, "questions.json"))}
    rows = [{"item": k, "id": v["id"], "arm": v["arm"], "type": tmap[v["id"]], "machine": v["judge"],
             "blind": items[k]["verdict"], "reason": items[k]["reason"]} for k, v in key.items()]
    arms = [x for x in L.ARMS if x in {r["arm"] for r in rows}]
    types = [t for t in TYPE_ORDER if t in {r["type"] for r in rows}]
    same, kappa = agreement(rows)
    as_rows = lambda k: [{"id": r["id"], "arm": r["arm"], "accuracy": {"verdict": r[k]}} for r in rows]

    T = [f"# 盲审回收 · {os.path.basename(a.run.rstrip('/'))} · 评分员 {a.rater}", "",
         f"回收 {len(rows)} 条（{c.now()}）；与机器判分逐条一致 {same} 条（{same / len(rows):.0%}），Cohen's κ = {kappa:.2f}。",
         "盲审与机器判分看到的是同一份材料（问题 / 参考要点 / 期望行为 / 评分规则）；盲审侧看不到臂标记、被引资料与机器判定。", "",
         *([f"> 回收备注：{a.note}", ""] if a.note else []),
         "## 两臂 × 两套判分", "",
         "| 分层 | " + " | ".join(f"{x} {y}" for x in arms for y in ("机器", "盲审")) + " |",
         "|" + "---|" * (1 + 2 * len(arms))]
    for t in types + ["all"]:
        xs = [r for r in rows if t == "all" or r["type"] == t]
        T.append(f"| {t}（{len(xs) // len(arms)} 题） | "
                 + " | ".join(cell([r for r in xs if r["arm"] == x], y) for x in arms for y in ("machine", "blind")) + " |")
    T += ["", "格式：对/部分/错/该答未答/不该答却答 · 均分（对=1 / 部分=0.5）", "",
          "### 配对比较——机器判分", L.paired(as_rows("machine"), arms), "",
          "### 配对比较——盲审", L.paired(as_rows("blind"), arms), "",
          "## 一致性", "",
          "| 机器 ＼ 盲审 | " + " | ".join(ZH[v] for v in L.VERDICTS) + " |", "|" + "---|" * (1 + len(L.VERDICTS))]
    for m in L.VERDICTS:
        T.append(f"| {ZH[m]} | " + " | ".join(str(sum(1 for r in rows if r["machine"] == m and r["blind"] == b)) for b in L.VERDICTS) + " |")
    T += ["", "| 切片 | 条数 | 逐条一致 | κ |", "|---|---|---|---|"]
    slices = [("全部", rows)] + [(x, [r for r in rows if r["arm"] == x]) for x in arms] + [(t, [r for r in rows if r["type"] == t]) for t in types]
    for name, xs in slices:
        s, k = agreement(xs)
        T.append(f"| {name} | {len(xs)} | {s}（{s / len(xs):.0%}） | {k:.2f} |")
    bad = [r for r in rows if r["machine"] != r["blind"]]
    T += ["", f"## 不一致的 {len(bad)} 条", "",
          "| 条目 | 题 | 分层 | 臂 | 机器 | 盲审 | 盲审理由 |", "|---|---|---|---|---|---|---|"]
    for r in sorted(bad, key=lambda r: (types.index(r["type"]), r["id"], r["arm"])):
        T.append(f"| {r['item']} | {r['id']} | {r['type']} | {r['arm']} | {ZH[r['machine']]} | {ZH[r['blind']]} | "
                 f"{r['reason'].replace('|', '／').replace(chr(10), ' ')} |")

    if a.compare:
        other = c.load_json(os.path.join(a.run, f"blind_verdicts.{a.compare}.json"))
        if not other:
            sys.exit(f"没有评分员 {a.compare} 的回收文件 blind_verdicts.{a.compare}.json（先回收它）")
        ob = {x["item"]: x["verdict"] for x in other["items"]}
        pairs = [{**r, "machine": ob[r["item"]]} for r in rows]      # 借同一套一致率算法：把「机器」一列换成另一名评分员
        s, k = agreement(pairs)
        diff = [p for p in pairs if p["machine"] != p["blind"]]
        T += ["", f"## 与评分员 {a.compare} 的一致性", "",
              f"逐条一致 {s} 条（{s / len(pairs):.0%}），Cohen's κ = {k:.2f}。", ""]
        for x in arms:
            xs = [p for p in pairs if p["arm"] == x]
            T.append(f"- {x}：{a.compare} {cell(xs, 'machine')}；{a.rater} {cell(xs, 'blind')}")
        T += ["", f"{a.compare} 口径下的配对：",
              L.paired([{"id": p["id"], "arm": p["arm"], "accuracy": {"verdict": p["machine"]}} for p in pairs], arms), "",
              f"### 两名评分员不一致的 {len(diff)} 条", "",
              f"| 条目 | 题 | 分层 | 臂 | {a.compare} | {a.rater} | {a.rater} 的理由 |", "|---|---|---|---|---|---|---|"]
        for p in sorted(diff, key=lambda p: (types.index(p["type"]), p["id"], p["arm"])):
            T.append(f"| {p['item']} | {p['id']} | {p['type']} | {p['arm']} | {ZH[p['machine']]} | {ZH[p['blind']]} | "
                     f"{p['reason'].replace('|', '／').replace(chr(10), ' ')} |")

    sheet_p = os.path.join(a.run, "blind_review.md")
    c.save_json(os.path.join(a.run, f"blind_verdicts.{a.rater}.json"),
                {"rater": a.rater, "at": c.now(), "source": a.verdicts, "sheet_sha": c.sha_file(sheet_p), "note": a.note,
                 "items": [{"item": k, **v} for k, v in items.items()]})
    open(os.path.join(a.run, f"blind_review.filled.{a.rater}.md"), "w", encoding="utf-8").write(
        fill_sheet(open(sheet_p, encoding="utf-8").read(), items))
    report = "\n".join(T) + "\n"
    open(os.path.join(a.run, f"blind_result.{a.rater}.md"), "w", encoding="utf-8").write(report)
    print(report)
    return 0


if __name__ == "__main__":
    sys.exit(main())
