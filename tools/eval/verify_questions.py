#!/usr/bin/env python3
"""题集机械核验（只读、零 LLM）：逐条检查题集，把证据锚点落成原文里的逐字引文，并生成审定表。

检查项：
  结构    id 唯一、type 合法、非未覆盖题至少 1 条证据、未覆盖题证据为空且 expect=refuse
  引文    每条 evidence.anchor 必须在原文文件里逐字命中；命中则外扩到句子边界存成 quote
          （锚点写错 → FAIL；仅空白差异 → WARN 后放行并记下规范化匹配）
  分层    conflict 题须同时有 side_a 与 side_b；locate 题锚点须带时间码 [mm:ss]
  偏向    题面与引文的字面重合度（字符二元组 Jaccard）——重合度高 = 关键词直接可检，低 = 更考验检索

用法：python3 tools/eval/verify_questions.py ~/kb-eval/questions/v0.draft.jsonl
产物：<同名>.verified.json（供 L1/L2 使用）、<同名>.review.md（给所有者审定）
退出码 = FAIL 的题数。
"""
import json, os, re, sys

BASE = os.path.expanduser("~/kb-storage/teams/916/projects/614")
TYPES = ("single_fact", "term_bridge", "cross_source", "locate", "conflict", "uncovered")
TYPE_ZH = {"single_fact": "单源事实", "term_bridge": "术语桥接", "cross_source": "跨源综合",
           "locate": "定位", "conflict": "未决冲突", "uncovered": "域内未覆盖"}
BOUNDARY = re.compile(r"[。！？!?；;]|(?<=[a-z\)\]”’0-9])\.(?=\s+[A-Z“])|\n")
TIMECODE = re.compile(r"\[\d{1,2}:\d{2}\]")


def norm(s):
    return re.sub(r"\s+", "", s)


def find_flex(text, anchor):
    """锚点定位。逐字命中 → (pos, True)；仅空白不同 → (pos, False)；未命中 → (-1, False)。

    空白差异分支：去掉全部空白后对齐，再把命中位置映射回原文下标（idx 表 = 原文非空白字符下标）。
    """
    i = text.find(anchor)
    if i >= 0:
        return i, True
    idx = [k for k, ch in enumerate(text) if not ch.isspace()]
    pos = norm("".join(text[k] for k in idx)).find(norm(anchor))
    return (idx[pos], False) if idx and pos >= 0 else (-1, False)


def sentence_span(text, i):
    """位置 i 所在的句子片段：从最近的前一个句子边界到最近的后一个边界（上限 500 字）。"""
    left = [m.end() for m in BOUNDARY.finditer(text[max(0, i - 500):i])]
    s = max(0, i - 500) + (left[-1] if left else 0)
    right = BOUNDARY.search(text, i)
    e = min(len(text), right.end() if right else i + 500, s + 500)
    return s, e


def bigrams(s):
    s = re.sub(r"[\s，。、？！,?!'\"“”‘’（）()：:；;《》<>·\-—/]", "", s).lower()
    return {s[i:i + 2] for i in range(len(s) - 1)}


def overlap(question, quotes):
    a = bigrams(question)
    b = set()
    for q in quotes:
        b |= bigrams(q)
    return len(a & b) / len(a) if a and b else 0.0


def load(path):
    items = []
    for ln, line in enumerate(open(path, encoding="utf-8"), 1):
        if line.strip():
            items.append((ln, json.loads(line)))
    return items


def verify(items):
    out, fails, seen = [], 0, set()
    for ln, q in items:
        problems, warns = [], []
        qid = q.get("id", f"?line{ln}")
        if qid in seen:
            problems.append("id 重复")
        seen.add(qid)
        if q.get("type") not in TYPES:
            problems.append(f"type 不合法: {q.get('type')}")
        if not q.get("question", "").strip():
            problems.append("题面为空")
        ev = q.get("evidence", [])
        if q["type"] == "uncovered":
            if ev or q.get("expect") != "refuse":
                problems.append("未覆盖题须 evidence 为空且 expect=refuse")
        else:
            if not ev:
                problems.append("没有证据")
            roles = set()
            for k, e in enumerate(ev):
                p = os.path.join(BASE, e.get("source", ""))
                if not os.path.isfile(p):
                    problems.append(f"证据{k+1} 文件不存在: {e.get('source')}")
                    continue
                text = open(p, encoding="utf-8", errors="replace").read()
                anchor, span = e.get("anchor", ""), None
                pos, exact = find_flex(text, anchor)
                if pos < 0:
                    problems.append(f"证据{k+1} 锚点未命中: {anchor!r}")
                else:
                    if not exact:
                        warns.append(f"证据{k+1} 锚点仅空白差异命中，已放行——建议改成逐字")
                    span = sentence_span(text, pos)
                e["_span"] = span
                e["_quote"] = re.sub(r"\s+", " ", text[span[0]:span[1]]).strip() if span else None
                e["_window"] = re.sub(r"\s+", " ", text[max(0, pos - 320):pos + 320]).strip() if pos >= 0 else None
                roles.add(e.get("role", "primary"))
            if q["type"] == "conflict" and not {"side_a", "side_b"} <= roles:
                problems.append("冲突题须同时有 side_a 与 side_b")
            if q["type"] == "locate" and not any(TIMECODE.search(e.get("anchor", "")) for e in ev):
                problems.append("定位题锚点须带时间码 [mm:ss]")
        quotes = [e.get("_quote") or "" for e in ev]
        rec = {"id": qid, "line": ln, "type": q["type"], "question": q["question"], "key_points": q.get("key_points", []),
               "expect": q.get("expect", "answer"), "notes": q.get("notes", ""), "owner": q.get("owner", ""),
               "evidence": [{k: v for k, v in e.items()} for e in ev], "overlap": round(overlap(q["question"], quotes), 3),
               "problems": problems, "warns": warns}
        out.append(rec)
        fails += bool(problems)
    return out, fails


def review_markdown(recs, src):
    L = [f"# 题集审定表 · {os.path.basename(src)}（{len(recs)} 题）", "",
         "> 每题末尾「所有者裁定」填：`保留` / `改：<说明>` / `删:<原因>`；全部处理完告诉我，我落成批准版再跑批。", "",
         "> 「字面重合度」= 题面与证据引文的字符二元组 Jaccard。高 = 题面关键词在原文里直接可检；低 = 更考验检索与术语桥接。两者都需要，但可据此判断某题是否太容易或措辞泄露答案。", ""]
    bad = [r["id"] for r in recs if r["problems"]]
    if bad:
        L += [f"**核验未通过的题：{', '.join(bad)}（审定前会修掉，先看内容即可）**", ""]
    for t in TYPES:
        group = [r for r in recs if r["type"] == t]
        if not group:
            continue
        L += [f"## {TYPE_ZH[t]}（{len(group)} 题）", ""]
        for r in group:
            L.append(f"### {r['id']}")
            L.append(f"- **问题**：{r['question']}")
            if r["key_points"]:
                L.append("- **要点**：" + "；".join(f"({i+1}) {k}" for i, k in enumerate(r["key_points"])))
            else:
                L.append("- **要点**：—（期望行为：说明知识库材料不足，不编造）")
            for e in r["evidence"]:
                role = "" if e.get("role", "primary") == "primary" else f"［{e['role']}］"
                L.append(f"- **证据**{role}：`{e['source']}`")
                L.append(f"  > **{e.get('_quote') or '（锚点未命中）'}**")
                if e.get("_window"):
                    L.append(f"  > …{e['_window']}…")
            L.append(f"- 字面重合度：{r['overlap']:.0%}" + (f"；备注：{r['notes']}" if r["notes"] else ""))
            if r["problems"] or r["warns"]:
                L.append(f"- ⚠ {' / '.join(r['problems'] + r['warns'])}")
            L += ["- **所有者裁定**：", ""]
    return "\n".join(L)


def main():
    if len(sys.argv) < 2:
        print(__doc__)
        return 2
    src = sys.argv[1]
    recs, fails = verify(load(src))
    stem = src[:-6] if src.endswith(".jsonl") else src
    with open(stem + ".verified.json", "w", encoding="utf-8") as f:
        json.dump(recs, f, ensure_ascii=False, indent=1)
    open(stem + ".review.md", "w", encoding="utf-8").write(review_markdown(recs, src))
    for r in recs:
        for p in r["problems"]:
            print(f"FAIL {r['id']} {p}")
        for w in r["warns"]:
            print(f"WARN {r['id']} {w}")
    print(f"[verify] {len(recs)} 题，FAIL {fails} → {stem}.review.md")
    return fails


if __name__ == "__main__":
    sys.exit(min(main(), 255))
