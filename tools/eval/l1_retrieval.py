#!/usr/bin/env python3
"""L1 检索层评测（只读、零 LLM）：每题的证据，三条检索形态各自检回没有、排第几。

  W5   生产形态 search(limit=5, rerank=false)：前 5 里是否有「证据页」（sources 含证据文件的页）→ hit@5、MRR
  W20  同接口 limit=20：区分「没检回」与「检回了但排在 5 名之外」
  R    原文索引 top-14：是否有块来自证据文件 → hit@14、MRR；是否有块含锚点原文 → anchor 命中
未覆盖题不评（没有证据）。W20 用的是 rerank=false 的候选池——精排只能重排、不能无中生有，所以这里不花 LLM。

用法：python3 tools/eval/l1_retrieval.py <verified.json> [--out ~/kb-eval/runs/l1-<ts>]
"""
import argparse
import json
import os
import re
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import common as c
import retrieve as R

sq = lambda s: re.sub(r"\s+", "", s)
TYPES = ["single_fact", "term_bridge", "cross_source", "locate", "conflict"]


def gold_pages(files):
    """{证据文件: {sources 含它的页路径}}。"""
    lit = ",".join("'" + f.replace("'", "''") + "'" for f in files)
    rows = c.psql("SELECT src, path FROM wiki_pages, jsonb_array_elements_text(sources) src "
                  "WHERE project_id=%d AND sources ?| ARRAY[%s]"
                  % (c.PROJECT_ID, lit))
    out = {f: set() for f in files}
    for src, path in rows:      # 查询会带回命中页的其它 sources，只留证据文件自己的
        if src in out:
            out[src].add(path)
    return out


def first_rank(items, gold):
    for i, x in enumerate(items, 1):
        if x in gold:
            return i
    return None


def evaluate(recs, idx):
    out = []
    for r in recs:
        files = sorted({e["source"] for e in r["evidence"] if e.get("source")})
        if r["type"] == "uncovered" or not files:
            continue
        t0 = time.time()
        w5 = c.search(r["question"], limit=5, rerank=False)
        t_w = time.time() - t0
        w20 = c.search(r["question"], limit=20, rerank=False)
        per_file = gold_pages(files)
        gp = set().union(*per_file.values())
        p5 = [x["path"] for x in w5["results"]]
        p20 = [x["path"] for x in w20["results"]]
        # 覆盖度：多证据题（跨源/冲突）两侧是否都检回——只检回一侧答不完整
        cov5 = sum(bool(set(p5) & v) for v in per_file.values()) / len(per_file)
        hits = idx.search(r["question"], top_k=R.R_TOP_K)
        anchors = [sq(e["anchor"]) for e in r["evidence"] if e.get("anchor")]
        r_files = [idx.chunks[d]["file"] for d, *_ in hits]
        out.append({
            "id": r["id"], "type": r["type"], "question": r["question"], "files": files,
            "gold_pages": len(gp), "w5_rank": first_rank(p5, gp), "w20_rank": first_rank(p20, gp),
            "w5_cov": round(cov5, 2),
            "w5_paths": p5, "w20_paths": p20, "w_mode": w5.get("mode"), "w_latency_s": round(t_w, 3),
            "r_rank": next((i for i, f in enumerate(r_files, 1) if f in files), None),
            "r_anchor_rank": next((i for i, (d, *_) in enumerate(hits, 1)
                                   if any(a in sq(idx.chunks[d]["text"]) for a in anchors)), None),
            "r_files": r_files[:5]})
    return out


def summarize(rows):
    def rate(sel, key, k):
        xs = [x for x in rows if sel(x)]
        if not xs:
            return "—"
        hit = sum(1 for x in xs if x[key] and x[key] <= k)
        mrr = sum(1.0 / x[key] for x in xs if x[key]) / len(xs)
        return f"{hit}/{len(xs)} ({hit / len(xs):.0%})  MRR {mrr:.2f}"
    types = sorted({x["type"] for x in rows}, key=TYPES.index)
    L = ["| 分层 | 题数 | W 证据页 hit@5 | W 两侧齐@5 | W hit@20 | R 证据文件 hit@14 | R 锚点命中@14 | W 证据页数=0 |",
         "|---|---|---|---|---|---|---|---|"]
    for t in types + ["all"]:
        sel = (lambda x: x["type"] == t) if t != "all" else (lambda x: True)
        xs = [x for x in rows if sel(x)]
        both = sum(x["w5_cov"] == 1 for x in xs)
        L.append(f"| {t} | {len(xs)} | {rate(sel, 'w5_rank', 5)} | {both}/{len(xs)} | {rate(sel, 'w20_rank', 20)} | "
                 f"{rate(sel, 'r_rank', R.R_TOP_K)} | {rate(sel, 'r_anchor_rank', R.R_TOP_K)} | "
                 f"{sum(1 for x in xs if x['gold_pages'] == 0)} |")
    return "\n".join(L)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("questions")
    ap.add_argument("--out", default=None)
    a = ap.parse_args()
    recs = c.load_json(a.questions)
    idx = R.RawIndex()
    t0 = time.time()
    rows = evaluate(recs, idx)
    out = a.out or os.path.join(c.HOME, "runs", "l1-" + time.strftime("%Y%m%d-%H%M%S"))
    c.write_jsonl(os.path.join(out, "l1.jsonl"), rows)
    table = summarize(rows)
    meta = {"questions": os.path.abspath(a.questions), "q_sha": c.sha_file(a.questions), "n": len(rows),
            "index_built_at": idx.meta.get("built_at"), "raw_fingerprint": idx.meta.get("raw_fingerprint"),
            "kb": c.kb_fingerprint(), "r_top_k": R.R_TOP_K, "seconds": round(time.time() - t0), "at": c.now()}
    c.save_json(os.path.join(out, "meta.json"), meta)
    open(os.path.join(out, "report.md"), "w", encoding="utf-8").write(
        "# L1 检索层评测\n\n" + f"题集 `{a.questions}`（{len(rows)} 题有证据）· 索引建于 {meta['index_built_at']} · "
        f"KB 指纹 {meta['kb']['sha']} · {meta['seconds']}s\n\n" + table +
        "\n\n## 逐题\n\n| 题 | 分层 | W@5 | W@20 | R@14 | R 锚点 | 证据页数 |\n|---|---|---|---|---|---|---|\n"
        + "\n".join(f"| {x['id']} | {x['type']} | {x['w5_rank'] or '✗'} | {x['w20_rank'] or '✗'} | "
                    f"{x['r_rank'] or '✗'} | {x['r_anchor_rank'] or '✗'} | {x['gold_pages']} |" for x in rows) + "\n")
    print(table)
    print(f"[l1] {len(rows)} 题 {meta['seconds']}s → {out}/report.md")
    return 0


if __name__ == "__main__":
    sys.exit(main())
