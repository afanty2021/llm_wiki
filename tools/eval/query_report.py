#!/usr/bin/env python3
"""查询日志报表（只读）：回答「同一问题一周被问几次」「哪些查询检不到东西」。

读 src-server 的 search_query_logs（迁移 022）；表不存在就提示未上线。
评测 harness 的流量（client = eval / selftest）一律排除——它不代表教师的需求。
SQL 只取原始行，汇总都在 Python 里做（一周的量级是几百到几千行）。

用法：python3 tools/eval/query_report.py [--days 7] [--min-len 2]
产物：~/kb-eval/querylog/report-<ts>.md，stdout 同内容。
"""
import argparse
import os
import sys
import time
from collections import Counter

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import common as c

EXCLUDED = ("eval", "selftest")
SQL = ("SELECT client, user_id, lower(regexp_replace(btrim(query), '\\s+', ' ', 'g')), result_count, "
       "coalesce((results -> 0 ->> 'score')::float, 0), (query ~ '^[\\x00-\\x7F]+$')::int "
       "FROM search_query_logs WHERE project_id = %d AND client NOT IN (%s) "
       "AND created_at > now() - interval '%d days'")


def fetch(days):
    rows = c.psql(SQL % (c.PROJECT_ID, ",".join(f"'{x}'" for x in EXCLUDED), days))
    return [(r[0], r[1], r[2].replace("|", "｜"), int(r[3]), float(r[4]), r[5] == "1") for r in rows]


def build(rows, days, min_len, top):
    n_users = len({r[1] for r in rows})
    L = [f"# 查询日志 · 近 {days} 天（项目 {c.PROJECT_ID}，已排除评测流量）", "",
         f"共 **{len(rows)}** 次检索，{n_users} 个用户，{len({r[2] for r in rows})} 个不同的问法。", ""]
    by_client = Counter(r[0] for r in rows)
    L += ["| 调用方 | 检索次数 |", "|---|---|"] + [f"| {k} | {v} |" for k, v in by_client.most_common()]
    ascii_n = sum(r[5] for r in rows)
    if rows:
        L += ["", f"查询语言：纯 ASCII（基本等于英文）{ascii_n / len(rows):.0%}，含非 ASCII {1 - ascii_n / len(rows):.0%}。"]
    rep = [(q, n, len({r[1] for r in rows if r[2] == q})) for q, n in Counter(r[2] for r in rows).items() if n >= min_len]
    rep.sort(key=lambda x: (-x[1], x[0]))
    L += ["", f"## 被反复问的问法（≥{min_len} 次：{len(rep)} 个，列前 {top}）", "", "| 问法 | 次数 | 用户数 |", "|---|---|---|"]
    L += [f"| {q} | {n} | {u} |" for q, n, u in rep[:top]] or ["| （无） | | |"]
    empty = [r[2] for r in rows if r[3] == 0]
    L += ["", f"## 零命中的查询（{len(empty)} 次）", ""] + ([f"- {q}" for q in sorted(set(empty))[:top]] or ["（无）"])
    weak = sorted({(r[2], r[3], r[4]) for r in rows if r[3] > 0 and r[4] < 0.004}, key=lambda x: x[2])
    L += ["", f"## 有命中但最高分 < 0.004 的查询（{len(weak)} 个，疑似没检到相关内容）", ""]
    L += [f"- {q}（返回 {n} 条，最高分 {s:.4f}）" for q, n, s in weak[:top]] or ["（无）"]
    L += ["", "> 「用户」只按 user_id 去重，不出姓名；问法做了小写与空白归一，同义不同词的不会合并。",
          "> 阈值 0.004 是生产检索 RRF 分数的经验值，样本多了再校。"]
    return "\n".join(L)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--days", type=int, default=7)
    ap.add_argument("--min-len", type=int, default=2, help="重复几次才算「被反复问」")
    ap.add_argument("--top", type=int, default=20)
    a = ap.parse_args()
    if c.psql("SELECT to_regclass('search_query_logs') IS NOT NULL")[0][0] != "t":
        print("查询日志未上线（search_query_logs 不存在）。上线 = 迁移 022 + 重建并重启 src-server。")
        return 1
    text = build(fetch(a.days), a.days, a.min_len, a.top)
    out = os.path.join(c.HOME, "querylog", "report-" + time.strftime("%Y%m%d-%H%M%S") + ".md")
    os.makedirs(os.path.dirname(out), exist_ok=True)
    open(out, "w", encoding="utf-8").write(text + "\n")
    print(text)
    print(f"\n[query_report] → {out}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
