#!/usr/bin/env python3
"""L0 预检（只读、零 LLM）：每次评测前跑，把「环境与数据是否适合开跑」机械化。

检查：
  1 服务可达   src-server 搜索 1 次、omlx 嵌入 1 次
  2 指纹       KB（页数/最大更新时间/向量数/摄取文件数）与原文层（文件数/字节数）
  3 页→源溯源  sources 指向盘上已不存在文件的引用数、至少缺 1 个源的页、源全部缺失的页、无页引用的源文件
  4 审核队列   review_items.search_queries 的语言占比（纯 ASCII ≈ 英文，与简体中文 wiki 错位）
  5 查询日志   search_query_logs 是否已上线；上线则给近 7 天各调用方的行数
  6 题集状态   ~/kb-eval/questions 下有哪些题集、批准标记是否有效
ok = 服务可达 且 指纹取得到；3/4 只报告不拦（它们是评测要回答的问题的一部分）。

产物：~/kb-eval/preflight/<ts>.json 与 latest.json；stdout 一段摘要。
"""
import json
import os
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import common as c

QDIR = os.path.expanduser("~/kb-eval/questions")


def sources_check():
    rows = c.psql("SELECT path, sources::text FROM wiki_pages WHERE project_id=%d "
                  "AND sources IS NOT NULL AND sources::text <> '[]'" % c.PROJECT_ID)
    referenced, refs, missing_refs = set(), 0, 0
    some_missing = all_missing = 0
    for path, sj in rows:
        srcs = json.loads(sj)
        referenced.update(srcs)
        miss = [s for s in srcs if not os.path.isfile(os.path.join(c.KB, s))]
        refs += len(srcs)
        missing_refs += len(miss)
        some_missing += bool(miss)
        all_missing += len(miss) == len(srcs)
    on_disk = set(c.raw_files())
    return {"pages_with_sources": len(rows), "refs": refs, "missing_refs": missing_refs,
            "pages_some_missing": some_missing, "pages_all_missing": all_missing,
            "source_files_on_disk": len(on_disk), "unreferenced_source_files": len(on_disk - referenced),
            "referenced_but_missing_files": len(referenced - on_disk)}


def review_queries_language():
    rows = c.psql("SELECT count(*) FROM review_items WHERE project_id=%d AND status='open'" % c.PROJECT_ID)
    qs = c.psql("SELECT q FROM review_items r, unnest(r.search_queries) q WHERE r.project_id=%d AND r.status='open'"
                % c.PROJECT_ID)
    total = len(qs)
    ascii_only = sum(q[0].isascii() for q in qs)
    return {"open_items": int(rows[0][0]), "queries": total, "ascii_only": ascii_only,
            "ascii_share": round(ascii_only / total, 3) if total else None}


def query_log_status():
    if not c.psql("SELECT to_regclass('search_query_logs') IS NOT NULL")[0][0] == "t":
        return {"deployed": False}
    rows = c.psql("SELECT coalesce(client,'?'), count(*), count(*) FILTER (WHERE created_at > now() - interval '7 days'), "
                  "count(DISTINCT user_id) FROM search_query_logs WHERE project_id=%d GROUP BY 1 ORDER BY 2 DESC" % c.PROJECT_ID)
    return {"deployed": True,
            "by_client": [{"client": r[0], "rows": int(r[1]), "rows_7d": int(r[2]), "users": int(r[3])} for r in rows]}


def question_sets():
    out = []
    for f in sorted(os.listdir(QDIR)) if os.path.isdir(QDIR) else []:
        if f.endswith(".jsonl"):
            n = sum(1 for ln in open(os.path.join(QDIR, f), encoding="utf-8") if ln.strip())
            out.append({"file": f, "items": n})
    approved = c.load_json(os.path.join(QDIR, "APPROVED"))
    # 与批准门同一套判定（12-08 复审 Info 8：这里原本自带一份不认 until 的旧判断，
    # 标记过期后摘要仍会印「批准标记有效」）；approved_file() 返回批准版路径即有效
    valid = approved is not None and c.approved_file() == approved.get("file")
    return {"sets": out, "approved": approved, "approved_valid": valid}


def run():
    r = {"at": c.now(), "project_id": c.PROJECT_ID, "checks": {}}
    ok = True
    for name, fn in (("kb", c.kb_fingerprint), ("raw", c.raw_fingerprint), ("sources", sources_check),
                     ("review_queries", review_queries_language), ("query_log", query_log_status),
                     ("question_sets", question_sets)):
        try:
            r["checks"][name] = fn()
        except Exception as e:  # 单项失败不掩盖其它项
            r["checks"][name] = {"error": str(e)[:300]}
            if name in ("kb", "raw"):      # 指纹取不到才算致命；其余检查失败只报告
                ok = False
    try:
        s = c.search("lesson plan", limit=1)
        r["checks"]["api"] = {"ok": True, "mode": s.get("mode")}
    except Exception as e:
        r["checks"]["api"] = {"ok": False, "error": str(e)[:300]}
        ok = False
    try:
        v = c.embed(["ping"])
        r["checks"]["omlx"] = {"ok": True, "dim": len(v[0])}
    except Exception as e:
        r["checks"]["omlx"] = {"ok": False, "error": str(e)[:300]}
        ok = False
    r["ok"] = ok
    return r


def summary(r):
    k, lines = r["checks"], []
    for name in ("api", "omlx"):
        lines.append(f"{name}: {'ok' if k[name].get('ok') else 'FAIL ' + k[name].get('error', '')}")
    if "sha" in k["kb"]:
        lines.append(f"KB: {k['kb']['pages']} 页 · 向量 {k['kb']['chunks']} · 摄取 {k['kb']['ingested_files']} 文件 · 指纹 {k['kb']['sha']}")
    if "sha" in k["raw"]:
        lines.append(f"原文层: {k['raw']['files']} 文件 · {k['raw']['bytes'] / 1e6:.1f} MB · 指纹 {k['raw']['sha']}")
    if "refs" in k["sources"]:
        s = k["sources"]
        lines.append(f"溯源: {s['refs']} 条引用中 {s['missing_refs']} 条指向盘上缺失的 {s['referenced_but_missing_files']} 个文件；"
                     f"至少缺 1 源的页 {s['pages_some_missing']}、源全缺的页 {s['pages_all_missing']}；无页引用的源文件 {s['unreferenced_source_files']}")
    if "queries" in k["review_queries"]:
        q = k["review_queries"]
        lines.append(f"审核队列查询: {q['queries']} 条，纯 ASCII {q['ascii_share']:.0%}" if q["queries"] else "审核队列查询: 无")
    for name, v in k.items():
        if isinstance(v, dict) and "error" in v:
            lines.append(f"{name}: 检查出错 {v['error']}")
    ql = k["query_log"]
    lines.append("查询日志: 未上线" if not ql.get("deployed") else
                 "查询日志: " + ", ".join(f"{x['client']}={x['rows']}（7 天 {x['rows_7d']}，{x['users']} 人）" for x in ql["by_client"]))
    qs = k["question_sets"]
    lines.append("题集: " + (", ".join(f"{x['file']}（{x['items']} 题）" for x in qs["sets"]) or "无")
                 + f"；批准标记{'有效' if qs['approved_valid'] else '无效/不存在'}")
    return "\n".join(lines)


def main():
    r = run()
    os.makedirs(os.path.join(c.HOME, "preflight"), exist_ok=True)
    c.save_json(os.path.join(c.HOME, "preflight", time.strftime("%Y%m%d-%H%M%S") + ".json"), r)
    c.save_json(os.path.join(c.HOME, "preflight", "latest.json"), r)
    print(summary(r))
    print(f"[preflight] ok={r['ok']}")
    return 0 if r["ok"] else 1


if __name__ == "__main__":
    sys.exit(main())
