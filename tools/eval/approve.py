#!/usr/bin/env python3
"""题集批准（所有者审定后跑一次）：把批准版题集落成 verified.json，并写 APPROVED 标记（文件路径 + 哈希）。

夜间入口只在 APPROVED 标记与批准版文件哈希一致时才跑 L2。批准版文件再改动 → 标记自动失效，需重新批准。
批准版 JSONL 每题须带 "owner": "keep"（或 "keep: <改动说明>"）——没写的题视为未裁定，不进批准版。

用法：python3 tools/eval/approve.py ~/kb-eval/questions/v0.approved.jsonl
"""
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import common as c
import verify_questions

QDIR = os.path.join(c.HOME, "questions")


def main():
    if len(sys.argv) < 2:
        print(__doc__)
        return 2
    src = sys.argv[1]
    items = verify_questions.load(src)
    kept = [(ln, q) for ln, q in items if str(q.get("owner", "")).startswith("keep")]
    dropped = [q.get("id") for _, q in items if not str(q.get("owner", "")).startswith("keep")]
    pending = [q.get("id") for _, q in items if not q.get("owner")]
    if pending:
        print(f"还有 {len(pending)} 题没有裁定（owner 为空）：{', '.join(pending)}")
        return 1
    recs, fails = verify_questions.verify(kept)
    if fails:
        print(f"批准版里有 {fails} 题核验未过，先修再批：")
        for r in recs:
            for p in r["problems"]:
                print(f"  {r['id']} {p}")
        return 1
    approved = os.path.join(QDIR, "approved.jsonl")
    c.write_jsonl(approved, [{k: v for k, v in q.items() if k != "owner"} | {"owner": q["owner"]} for _, q in kept])
    verified = os.path.join(QDIR, "approved.verified.json")
    c.save_json(verified, recs)
    c.save_json(os.path.join(QDIR, "APPROVED"), {"file": verified, "sha": c.sha_file(verified), "at": c.now(),
                                                 "source": os.path.abspath(src), "kept": len(kept), "dropped": dropped})
    print(f"[approve] 批准 {len(kept)} 题（剔除 {len(dropped)}：{', '.join(dropped) or '无'}）→ {verified}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
