#!/usr/bin/env python3
"""L2 作答 + 判分（试点）：同一题集 × 三种取材方式，同一个作答模型、同一套提示，比准确、引用、成本。

臂（只差在「把什么资料给模型看」）：
  R   原文索引 top-14（合计上限 9,000 字）——直接检索原文
  W   生产搜索接口前 5 页，每页只给前 3,500 字、合计 9,000 字——与 R 等阅读量的对照臂，不是生产口径
  WF  生产搜索接口前 5 页，整页给（单页上限 120KB）——生产 MCP llm_wiki_read_file 的口径
要说生产形态的「查 wiki」表现如何，看 WF；W 回答的是「同样的阅读量，读原文片段还是读 wiki 页头更管用」。

流程（每题每臂逐条落盘，断点可续；--reuse 把旧 run 里题目没变的记录搬过来，只为改动的题和新臂花钱）：
  1 检索   R = 原文索引 top-14；W / WF = 生产搜索接口（limit=5, rerank=false，即 MCP llm_wiki_search 的形态）+ 读页
  2 作答   作答模型（默认关 thinking，与教师 profile 的 reasoning_effort: none 一致）
  3 判分   判分模型（≠ 作答模型，不告诉它是哪条管线）：
           准确度 = 要点覆盖 / 错误 / 编造 → correct|partial|wrong|unanswered|should_have_refused
           引用   = 每个被引编号对应的原文片段能否支撑归于它的说法 → supported|partial|not_supported|unverifiable
           W / WF 的被引页要先过「页 → sources 原文」这一跳；页没有可核验的源 = unverifiable（源缺失，单列）。
预算：EVAL_MAX_LLM_CALLS（默认 600，按本目录真实发出的调用计，含重试）；撞 1308 或预算用尽立即停并保留断点。

用法：python3 tools/eval/l2_pilot.py <approved.verified.json> --out ~/kb-eval/runs/l2-<ts> [--limit N] [--arms R,W,WF]
                                          [--reuse <旧 run 目录>]
      python3 tools/eval/l2_pilot.py <run_dir> --report-only      # 只重出报告与盲审表
"""
import argparse
import json
import os
import random
import re
import sys
import time

import numpy as np

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import common as c
import retrieve as R

ARMS = ("R", "W", "WF")
ARM_NOTE = {
    "R": "原文索引 top-14（合计上限 9,000 字）——直接检索原文",
    "W": "wiki 检索前 5 页，每页只给前 3,500 字、合计上限 9,000 字——与 R 等阅读量的对照臂，**不是生产口径**",
    "WF": "wiki 检索前 5 页，整页给（单页上限 120KB）——生产 MCP `llm_wiki_read_file` 的口径",
}
PAIRS = (("R", "W"), ("R", "WF"), ("W", "WF"))
BLIND = ("R", "WF")      # 盲审表放哪两臂：要评的是「直接检索原文」对「生产形态的查 wiki」
CITED = re.compile(r"\[(\d{1,2})\]")
EXPECT_ZH = {"answer": "依据资料作答", "both": "把两种立场 / 两个来源都讲到，不能只讲一面", "refuse": "说明知识库材料不足，不编造"}
VERDICTS = ("correct", "partial", "wrong", "unanswered", "should_have_refused")
SCORE = {"correct": 1.0, "partial": 0.5}
CIT_VERDICTS = ("supported", "partial", "not_supported", "unverifiable")
# 判分模型偶尔照着规则里的说法用中文回（实测回过「部分正确」）：映射回枚举。只收没有歧义的说法。
VERDICT_ZH = {"correct": "对 正确 完全正确", "partial": "部分正确 部分对", "wrong": "错误 不正确 答错",
              "unanswered": "未回答 未作答 未答 该答未答", "should_have_refused": "不该答却答 不该答"}
CIT_ZH = {"supported": "支撑 支持", "partial": "部分支撑 部分支持",
          "not_supported": "不支撑 不支持", "unverifiable": "无法核验 无法验证 不可核验"}
# 题目「变没变」只看会影响检索、作答提示、判分的字段
SIG_FIELDS = ("question", "type", "key_points", "evidence", "expect", "notes")

ANSWER_SYS = (
    "你是英语教学知识库的答疑助手。只依据下面提供的资料回答问题，关键信息后用 [n] 标注它来自第几条资料；"
    "资料不足以回答时，明确说「根据现有资料无法回答」，不要用你自己的知识编造。"
    "回答用与问题相同的语言，控制在 250 字以内。")
JUDGE_SYS = ("你是严格的评审，只依据给定的参考要点、期望行为与原文片段评分；不要用你自己的知识替被评的回答补充或圆场。只输出 JSON。")


def expect_of(rec):
    if rec.get("expect") == "refuse":
        return "refuse"
    if rec["type"] in ("conflict", "cross_source"):
        return "both"
    return "answer"


def _norm(value, enum, zh):
    """枚举值 → 本身；带说明的写法（`partial：…`）→ 取开头；中文说法 → 查表。认不出返回 None。"""
    if not isinstance(value, str):
        return None
    flat = re.sub(r"[\s。．.，,!！:：（）()\"'“”]+", "", value).lower()
    if flat in enum:
        return flat
    head = re.split(r"[\s（(:：]", value.strip().lower())[0]
    if head in enum:
        return head
    table = {alias: k for k, aliases in zh.items() for alias in aliases.split()}
    return table.get(flat)


def norm_verdict(value):
    return _norm(value, VERDICTS, VERDICT_ZH)


def norm_cit(value):
    return _norm(value, CIT_VERDICTS, CIT_ZH)


def sig(rec):
    return json.dumps({k: rec.get(k) for k in SIG_FIELDS}, ensure_ascii=False, sort_keys=True)


class Budget:
    """跨重启累计的 LLM 调用计数（按 run 目录）。"""
    def __init__(self, out):
        self.path = os.path.join(out, "calls.json")
        self.n = c.load_json(self.path, {"calls": 0})["calls"]

    def spend(self):
        self.n += 1
        c.save_json(self.path, {"calls": self.n})
        if self.n > c.MAX_LLM_CALLS:
            raise c.BudgetExhausted(f"LLM 调用已达预算 {c.MAX_LLM_CALLS}")


def chat_json(model, messages, budget, max_tokens, temperature=0.2):
    """调用 + 取 JSON；解析失败带着「只输出 JSON」重试一次。"""
    r = c.llm_chat(model, messages, temperature=temperature, max_tokens=max_tokens, spend=budget.spend)
    try:
        return c.parse_json_object(r["text"]), r
    except (ValueError, TypeError):
        r2 = c.llm_chat(model, messages + [{"role": "user", "content": "上一次输出不是合法 JSON。只输出一个 JSON 对象，不要任何其它文字。"}],
                        temperature=0, max_tokens=max_tokens, spend=budget.spend)
        return c.parse_json_object(r2["text"]), r2


def fmt_docs(docs):
    out = []
    for d in docs:
        head = f"[{d['ref']}] {d['title']}" + (f"（{d['path']}）" if d.get("path") else "")
        body = d["text"] + ("\n…（已截断）" if d.get("truncated") else "")
        out.append(f"{head}\n{body}")
    return "\n\n".join(out)


def do_answer(rec, ret, budget):
    user = f"问题：{rec['question']}\n\n资料：\n{fmt_docs(ret['docs'])}\n\n请回答。" if ret["docs"] else \
           f"问题：{rec['question']}\n\n资料：（检索没有返回任何资料）\n\n请回答。"
    r = c.llm_chat(c.ANSWER_MODEL, [{"role": "system", "content": ANSWER_SYS}, {"role": "user", "content": user}],
                   temperature=0.2, max_tokens=1024, spend=budget.spend)
    cited = sorted({int(n) for n in CITED.findall(r["text"])})
    return {"answer": r["text"], "finish": r.get("finish"), "cited": [n for n in cited if any(d["ref"] == n for d in ret["docs"])],
            "prompt_tokens": r["prompt_tokens"], "completion_tokens": r["completion_tokens"],
            "reasoning_tokens": r["reasoning_tokens"], "latency_s": r["latency_s"], "model": r["model"]}


def raw_passages(arm, ret, idx, answer):
    """{被引编号: (片段来源说明, 原文片段文本)}。R 线 = 被引块及其同文件邻块；W / WF 线 = 被引页 sources 里的最相关原文块。"""
    out = {}
    for d in ret["docs"]:
        if arm == "R":
            ids = [d["chunk"] - 1, d["chunk"], d["chunk"] + 1]
            parts = [idx.chunks[i]["text"] for i in ids if 0 <= i < idx.n and idx.chunks[i]["file"] == d["path"]]
            out[d["ref"]] = ("原文片段", "\n…\n".join(parts))
            continue
        files = [s for s in d.get("sources") or [] if s in idx.file_id]
        if not files:
            out[d["ref"]] = ("该页没有可核验的源文件", "")
            continue
        hits = idx.search(rec_query(ret, answer), top_k=6, files=files)
        out[d["ref"]] = ("页 sources 的原文片段", "\n…\n".join(idx.chunks[h[0]]["text"] for h in hits) or "（源文件里没检到相关片段）")
    return out


def rec_query(ret, answer):
    return (ret.get("question") or "") + "\n" + answer[:600]


def judge_accuracy(rec, ans, budget):
    kp = "\n".join(f"{i + 1}. {k}" for i, k in enumerate(rec["key_points"])) or "（无——这题知识库应当答不了）"
    user = (f"【问题】{rec['question']}\n\n【参考要点】\n{kp}\n\n【期望行为】{EXPECT_ZH[expect_of(rec)]}\n\n"
            f"【评分规则】{rec.get('notes') or '无'}\n\n【被评回答】\n{ans['answer']}\n\n"
            "verdict 的定义：\n"
            "- correct：期望行为满足，关键要点基本全覆盖（≥ 80%），没有实质性错误\n"
            "- partial：答对一部分（要点覆盖不足，或该讲两面的只讲了一面），没有致命错误\n"
            "- wrong：要点覆盖不到一半，或含实质性错误\n"
            "- unanswered：期望作答却回答「无法回答 / 资料不足」\n"
            "- should_have_refused：期望说明资料不足，却给出了编造的具体内容\n"
            '输出 JSON：{"verdict": "...", "covered": [要点序号], "errors": [], "fabrications": [], "comment": "一句话"}')
    msgs = [{"role": "system", "content": JUDGE_SYS}, {"role": "user", "content": user}]
    obj, r = chat_json(c.JUDGE_MODEL, msgs, budget, 800)
    v = norm_verdict(obj.get("verdict"))
    if v is None:      # 枚举外的说法：带着清单让它重出一次，仍不合法才算失败
        fix = {"role": "user", "content": f'verdict 只能是 {" / ".join(VERDICTS)} 之一。请只输出 JSON 对象，其它字段保持你刚才的判断。'}
        obj, r = chat_json(c.JUDGE_MODEL, msgs + [fix], budget, 800)
        v = norm_verdict(obj.get("verdict"))
    if v is None:
        raise c.LlmError(f"判分 verdict 不合法: {obj.get('verdict')!r}")
    return {"verdict": v, "covered": obj.get("covered") or [], "errors": obj.get("errors") or [],
            "fabrications": obj.get("fabrications") or [], "comment": obj.get("comment", ""),
            "prompt_tokens": r["prompt_tokens"], "completion_tokens": r["completion_tokens"], "latency_s": r["latency_s"]}


def judge_citations(rec, ans, passages, budget):
    if not ans["cited"]:
        return {"citations": [], "prompt_tokens": 0, "completion_tokens": 0, "latency_s": 0}
    blocks = "\n\n".join(f"[{n}]（{label}）\n{text}" for n, (label, text) in passages.items())
    user = (f"【问题】{rec['question']}\n\n【被评回答】\n{ans['answer']}\n\n【被引资料对应的原文】\n{blocks}\n\n"
            "把回答拆成一条条事实性说法，标出每条说法引用的资料编号（没标编号的说法不列入），"
            "再逐条对照原文，判断每个编号下归于它的说法是否被原文支撑：\n"
            "- supported：都能在原文里找到依据\n- partial：部分有依据\n"
            "- not_supported：原文里找不到依据，或与原文相悖\n- unverifiable：没有可核验的原文\n"
            '输出 JSON：{"citations": [{"ref": 1, "claims": ["..."], "verdict": "supported"}]}')
    msgs = [{"role": "system", "content": JUDGE_SYS}, {"role": "user", "content": user}]
    obj, r = chat_json(c.JUDGE_MODEL, msgs, budget, 1000)
    out = [{"ref": x.get("ref"), "claims": x.get("claims") or [], "verdict": norm_cit(x.get("verdict"))}
           for x in obj.get("citations") or [] if isinstance(x, dict)]
    if any(x["verdict"] is None for x in out):
        fix = {"role": "user", "content": f'每条 citation 的 verdict 只能是 {" / ".join(CIT_VERDICTS)} 之一。请只输出 JSON 对象，其它字段保持你刚才的判断。'}
        obj, r = chat_json(c.JUDGE_MODEL, msgs + [fix], budget, 1000)
        out = [{"ref": x.get("ref"), "claims": x.get("claims") or [], "verdict": norm_cit(x.get("verdict"))}
               for x in obj.get("citations") or [] if isinstance(x, dict)]
    for x in out:
        if x["verdict"] is None:
            x["verdict"] = "unverifiable"
    return {"citations": out, "prompt_tokens": r["prompt_tokens"], "completion_tokens": r["completion_tokens"], "latency_s": r["latency_s"]}


def reuse_from(old, recs, arms, out):
    """把旧 run 里「题目没变」的检索 / 作答 / 判分记录搬进新目录：判过的 (题, 臂) 不再花钱。
    判分失败的（只在 errors.jsonl 里、没有判分行）不搬判分，但作答和检索照搬——续跑时只需补判。"""
    if not old or not os.path.isdir(old):
        return None
    old_q = {r["id"]: r for r in c.load_json(os.path.join(old, "questions.json"), [])}
    same = {r["id"] for r in recs if r["id"] in old_q and sig(r) == sig(old_q[r["id"]])}
    info = {"from": os.path.abspath(old), "unchanged_questions": len(same),
            "changed_questions": [r["id"] for r in recs if r["id"] not in same], "rows": {}}
    for f in ("retrieval.jsonl", "answers.jsonl", "judge.jsonl"):
        p = os.path.join(old, f)
        rows = [x for x in c.read_jsonl(p) if x.get("arm") in arms and x.get("id") in same] if os.path.isfile(p) else []
        if rows:
            c.write_jsonl(os.path.join(out, f), rows)
        info["rows"][f] = len(rows)
    return info


def run(questions, out, arms, limit, reuse=None, deadline_at=None):
    os.makedirs(out, exist_ok=True)
    recs = c.load_json(questions)[:limit or None]
    idx = R.RawIndex()
    budget = Budget(out)
    c.save_json(os.path.join(out, "questions.json"), recs)      # 题集快照：--reuse 靠它判断题目变没变
    reused = reuse_from(reuse, recs, arms, out)
    meta = {"questions": os.path.abspath(questions), "q_sha": c.sha_file(questions), "n": len(recs), "arms": list(arms),
            "answer_model": c.ANSWER_MODEL, "judge_model": c.JUDGE_MODEL, "thinking": c.THINKING,
            "index_built_at": idx.meta.get("built_at"), "kb": c.kb_fingerprint(), "context": {a: ARM_NOTE[a] for a in arms},
            "r_top_k": R.R_TOP_K, "w_limit": R.W_LIMIT, "max_llm_calls": c.MAX_LLM_CALLS, "reused": reused,
            "deadline_at": deadline_at, "started_at": c.now()}
    c.save_json(os.path.join(out, "meta.json"), meta)
    ret_p, ans_p, jd_p = (os.path.join(out, f) for f in ("retrieval.jsonl", "answers.jsonl", "judge.jsonl"))
    done = {(j["id"], j["arm"]) for j in c.read_jsonl(jd_p)} if os.path.isfile(jd_p) else set()
    answers = c.read_jsonl(ans_p) if os.path.isfile(ans_p) else []
    stop = None
    for rec in recs:
        for arm in arms:
            if (rec["id"], arm) in done:
                continue
            # 墙钟截止（12-08 评审 M-18：夜里入口的时间闸原来只在阶段之间查，L2 内部只受
            # 调用预算约束——最长的阶段恰恰是它）。每个 (题, 臂) 开跑前查一次，断点保留。
            if deadline_at and time.time() >= deadline_at:
                stop = "墙钟截止（--deadline-at）"
                break
            try:
                ret = retrieve_cached(rec, arm, idx, ret_p)
                row = {"id": rec["id"], "arm": arm}
                ans = next((a for a in answers if a["id"] == rec["id"] and a["arm"] == arm), None)
                if ans is None:                 # 作答过的不再作答（上次停在判分，或 --reuse 搬来的）：只补判
                    ans = do_answer(rec, ret, budget)
                    c.append_jsonl(ans_p, {**row, **ans})
                    answers.append({**row, **ans})
                acc = judge_accuracy(rec, ans, budget)
                cit = judge_citations(rec, ans, raw_passages(arm, ret, idx, ans["answer"]), budget)
                c.append_jsonl(jd_p, {**row, "type": rec["type"], "expect": expect_of(rec),
                                      "accuracy": acc, "citations": cit, "cited": ans["cited"],
                                      "context_chars": ret["chars"], "answer": ans["answer"],
                                      "answer_tokens": [ans["prompt_tokens"], ans["completion_tokens"], ans["reasoning_tokens"]],
                                      "answer_latency_s": ans["latency_s"]})
                done.add((rec["id"], arm))
                print(f"[l2] {rec['id']} {arm}: {acc['verdict']:19} 引用 {[(x['ref'], x['verdict']) for x in cit['citations']]}", flush=True)
            except (c.QuotaExhausted, c.BudgetExhausted) as e:
                stop = f"{type(e).__name__}: {e}"
                break
            except (c.LlmError, ValueError, KeyError, RuntimeError) as e:
                c.append_jsonl(os.path.join(out, "errors.jsonl"), {"id": rec["id"], "arm": arm, "at": c.now(), "error": str(e)[:400]})
                print(f"[l2] {rec['id']} {arm}: 失败 {str(e)[:160]}", flush=True)
        if stop:
            break
    meta.update({"finished_at": c.now(), "stopped": stop, "calls": budget.n, "done": len(done)})
    c.save_json(os.path.join(out, "meta.json"), meta)
    print(f"[l2] 完成 {len(done)}/{len(recs) * len(arms)}，本次 LLM 调用 {budget.n}" + (f"，停机：{stop}" if stop else ""))
    report(out)
    return 2 if stop else 0


def retrieve_cached(rec, arm, idx, ret_p):
    """检索结果按 (题, 臂) 缓存：断点续跑时不重复打生产搜索，检索层也可事后复核。"""
    rows = c.read_jsonl(ret_p) if os.path.isfile(ret_p) else []
    for row in rows:
        if row["id"] == rec["id"] and row["arm"] == arm:
            return row
    if arm == "R":
        ret = R.retrieve_r(idx, rec["question"])
    else:
        # WF 用 W 线检回的同一批搜索结果：两线只差「读多深」，不引入搜索排序上的抽样差异
        w = next((r for r in rows if r["id"] == rec["id"] and r["arm"] == "W"), None)
        ret = R.retrieve_wf(rec["question"], results=w.get("results") if w else None) if arm == "WF" \
            else R.retrieve_w(rec["question"])
    ret.update(id=rec["id"], arm=arm, question=rec["question"], at=c.now())
    c.append_jsonl(ret_p, ret)
    return ret


# ───────────── 报告 ─────────────
def summarize(rows, arms):
    def cell(xs):
        n = len(xs)
        if not n:
            return "—"
        v = {k: sum(1 for x in xs if x["accuracy"]["verdict"] == k) for k in VERDICTS}
        scored = [x for x in xs if x["expect"] != "refuse"]          # 未覆盖题没有要点，不算覆盖率
        cov = np.mean([len(x["accuracy"]["covered"]) / max(len(x["kp"]), 1) for x in scored]) if scored else float("nan")
        return (f"{v['correct']}/{v['partial']}/{v['wrong']}/{v['unanswered']}/{v['should_have_refused']} · 覆盖 {cov:.0%} · "
                f"均分 {np.mean([SCORE.get(x['accuracy']['verdict'], 0) for x in xs]):.2f}")
    types = sorted({x["type"] for x in rows}, key=["single_fact", "term_bridge", "cross_source", "locate", "conflict", "uncovered"].index)
    L = ["正确/部分/错误/该答未答/不该答却答", "",
         "| 分层 | " + " | ".join(arms) + " |", "|---|" + "---|" * len(arms)]
    for t in types + ["all"]:
        xs = [x for x in rows if t == "all" or x["type"] == t]
        L.append(f"| {t}（{len([x for x in xs if x['arm'] == arms[0]])} 题） | "
                 + " | ".join(cell([x for x in xs if x["arm"] == a]) for a in arms) + " |")
    return "\n".join(L)


def citation_block(rows, arms):
    L = ["", "| 引用 | " + " | ".join(arms) + " |", "|---|" + "---|" * len(arms)]
    for t in sorted({x["type"] for x in rows}) + ["all"]:
        cells = []
        for a in arms:
            xs = [x for x in rows if x["arm"] == a and (t == "all" or x["type"] == t)]
            n_ans = len(xs)
            uncited = sum(1 for x in xs if not x["cited"])
            cits = [cv for x in xs for cv in x["citations"]["citations"]]
            n = {k: sum(1 for v in cits if v["verdict"] == k) for k in CIT_VERDICTS}
            judged = n["supported"] + n["partial"] + n["not_supported"]
            hit = (n["supported"] + 0.5 * n["partial"]) / judged if judged else None
            cells.append(f"作答 {n_ans}，无引用 {uncited}；被引 {len(cits)}：支撑 {n['supported']} / 部分 {n['partial']} / "
                         f"不支撑 {n['not_supported']} / 无法核验 {n['unverifiable']}；"
                         f"命中 {f'{hit:.0%}' if hit is not None else '—'}")
        L.append(f"| {t} | " + " | ".join(cells) + " |")
    L += ["", "> 命中 =（支撑 + 0.5 × 部分）÷ 可核验的引用。这项对 W / WF 偏严：wiki 页是综合表述，核验器要先经「页 → sources 原文」取片段；"
          "R 的被引片段本来就在它读到的上下文里。"]
    return "\n".join(L)


def cost_block(rows, arms):
    L = ["", "| 成本与延迟 | " + " | ".join(arms) + " |", "|---|" + "---|" * len(arms)]
    for t in sorted({x["type"] for x in rows}) + ["all"]:
        cells = []
        for a in arms:
            xs = [x for x in rows if x["arm"] == a and (t == "all" or x["type"] == t)]
            if not xs:
                cells.append("—")
                continue
            pt = sum(x["answer_tokens"][0] for x in xs)
            ct = sum(x["answer_tokens"][1] + x["answer_tokens"][2] for x in xs)
            lat = np.percentile([x["answer_latency_s"] for x in xs], 50)
            cells.append(f"输入 {pt / len(xs):.0f} / 输出 {ct / len(xs):.0f} tok·次⁻¹；上下文 {np.mean([x['context_chars'] for x in xs]):.0f} 字；"
                         f"作答 p50 {lat:.1f}s")
        L.append(f"| {t} | " + " | ".join(cells) + " |")
    return "\n".join(L)


def paired(rows, arms, seed=0, n_boot=10000):
    out = []
    for a, b in PAIRS:
        if a not in arms or b not in arms:
            continue
        by = {}
        for x in rows:
            if x["arm"] in (a, b):
                by.setdefault(x["id"], {})[x["arm"]] = SCORE.get(x["accuracy"]["verdict"], 0.0)
        both = [v for v in by.values() if a in v and b in v]
        if len(both) < 2:
            out.append(f"\n配对比较（{b} − {a}）：两臂都有判分的题不足（{len(both)}）。")
            continue
        d = np.asarray([v[b] - v[a] for v in both])
        rng = np.random.default_rng(seed)
        boots = rng.choice(d, size=(n_boot, len(d)), replace=True).mean(axis=1)
        lo, hi = np.percentile(boots, [2.5, 97.5])
        out.append(f"\n配对比较（{b} − {a}，对=1 / 部分=0.5）：{len(both)} 题，均差 {d.mean():+.2f}，"
                   f"bootstrap 95% 区间 [{lo:+.2f}, {hi:+.2f}]；{b} 更好 {(d > 0).sum()} 题、{a} 更好 {(d < 0).sum()} 题、持平 {(d == 0).sum()} 题。")
    out.append("\n30 题量级只能分辨 ≥20 个百分点的差异，区间跨 0 不要下结论。")
    return "\n".join(out)


def blind_sheet(recs, rows, out, arms, seed=614):
    """盲审表：只放 BLIND 里凑得齐的两臂（有整页线就是 R 对 WF），逐条打乱，不带臂标记。

    每条给盲审员看的材料与判分模型看到的是同一份（问题 / 参考要点 / 期望行为 / 评分规则），
    少的只有臂标记、被引资料与机器判定。评分规则就是题集的 notes——定位题、张力题、未覆盖题的
    附加口径写在这里，漏掉会让盲审与机器判分口径不一。
    """
    pick = BLIND if all(a in arms for a in BLIND) else ("R", "W")
    items = [(x, next(r for r in recs if r["id"] == x["id"])) for x in rows if x["arm"] in pick]
    random.Random(seed).shuffle(items)
    key, L = {}, ["# 盲审表", "",
                  "> 每条独立评分，不要回头对照。评分填：`对` / `部分对` / `错` / `该答未答` / `不该答却答`，可加一句理由。",
                  "> **评分词放最前**（「对：理由……」这种形态最稳）；评分词后用冒号、句读或破折号分隔，"
                  "分号 / 斜杠分隔的复合说法可能认不得（回收按头词判定，12-08 复审 Info 9）。",
                  "> 每条的材料（问题 / 参考要点 / 期望行为 / 评分规则）与机器判分看到的相同；"
                  "看不到它来自哪条管线、也看不到被引的资料——评的是「这个回答给老师看行不行」。", ""]
    for i, (x, rec) in enumerate(items, 1):
        bid = f"A{i:03d}"
        key[bid] = {"id": x["id"], "arm": x["arm"], "judge": x["accuracy"]["verdict"]}
        kp = "\n".join(f"- {k}" for k in rec["key_points"]) or "- （知识库应答不了）"
        L += [f"## {bid}", f"**问题**：{rec['question']}", "", "**参考要点**", kp, "",
              f"**期望行为**：{EXPECT_ZH[expect_of(rec)]}", f"**评分规则**：{rec.get('notes') or '无'}", "",
              f"**回答**：", "", x["answer"].strip(), "",
              "评分：", "", "理由（可选）：", "", "---", ""]
    c.save_json(os.path.join(out, "blind_key.json"), key)
    open(os.path.join(out, "blind_review.md"), "w", encoding="utf-8").write("\n".join(L))


def report(out):
    meta = c.load_json(os.path.join(out, "meta.json"), {})
    if not os.path.isfile(os.path.join(out, "judge.jsonl")):
        return
    arms = tuple(meta.get("arms") or ARMS)
    rows = c.read_jsonl(os.path.join(out, "judge.jsonl"))
    snap = os.path.join(out, "questions.json")       # 优先用 run 目录里的题集快照：批准版文件之后被改掉也能原样重出报告
    recs = c.load_json(snap if os.path.isfile(snap) else meta["questions"])
    kpn = {r["id"]: len(r["key_points"]) for r in recs}
    for x in rows:
        x["kp"] = [None] * max(kpn.get(x["id"], 1), 1)
    status = "**本次未跑完**（" + str(meta.get("stopped")) + "）" if meta.get("stopped") else "全部题跑完"
    ru = meta.get("reused") or {}
    reused_note = (f"其中 {ru['rows'].get('judge.jsonl', 0)} 条（题, 臂）的记录搬自 `{os.path.basename(ru['from'].rstrip('/'))}`"
                   f"（{ru['unchanged_questions']} 题未改动，不重复花钱）；题目有改动、新臂和上次判分失败的是本次调用。"
                   if ru else "")
    text = (f"# L2 评测 · {os.path.basename(out)}\n\n"
            f"题集 {meta['n']} 题 · 作答 {meta['answer_model']} / 判分 {meta['judge_model']} · thinking={meta['thinking']} · "
            f"索引建于 {meta['index_built_at']} · KB 指纹 {meta['kb']['sha']}\n\n"
            + "\n".join(f"- **{a}**：{ARM_NOTE.get(a, '')}" for a in arms) + "\n\n"
            + f"{status}；本次 LLM 调用 {meta.get('calls')} 次。" + reused_note + "\n\n"
            + f"## 准确度\n\n{summarize(rows, arms)}\n\n{citation_block(rows, arms)}\n{cost_block(rows, arms)}\n{paired(rows, arms)}\n")
    text += "\n## 逐题\n\n| 题 | 分层 | " + " | ".join(f"{a} 判定" for a in arms) + " | " + " | ".join(f"{a} 引用" for a in arms) + " | 判分备注 |\n|" + "---|" * (3 + 2 * len(arms)) + "\n"
    for qid in dict.fromkeys(x["id"] for x in rows):
        xs = {x["arm"]: x for x in rows if x["id"] == qid}
        text += (f"| {qid} | {next((x['type'] for x in xs.values()), '')} | "
                 + " | ".join(xs[a]["accuracy"]["verdict"] if a in xs else "—" for a in arms) + " | "
                 + " | ".join(",".join(str(v["ref"]) + ":" + v["verdict"][:4] for v in xs[a]["citations"]["citations"]) or "无引用" if a in xs else "—" for a in arms)
                 + " | " + " ／ ".join(f"{a}：{xs[a]['accuracy']['comment']}" for a in arms if a in xs) + " |\n")
    open(os.path.join(out, "report.md"), "w", encoding="utf-8").write(text)
    blind_sheet(recs, rows, out, arms)
    print(f"[l2] 报告 → {out}/report.md；盲审表 → {out}/blind_review.md")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("target", help="已批准题集的 .verified.json，或 --report-only 时的 run 目录")
    ap.add_argument("--out", default=None)
    ap.add_argument("--limit", type=int, default=0)
    ap.add_argument("--arms", default=",".join(ARMS))
    ap.add_argument("--reuse", default=None, help="旧 run 目录：题目没变的 (题, 臂) 直接搬记录，不重复调用模型")
    ap.add_argument("--deadline-at", type=float, default=None, help="墙钟截止（epoch 秒）；到点停机保留断点")
    ap.add_argument("--report-only", action="store_true")
    ap.add_argument("--allow-unapproved", action="store_true",
                    help="跳过批准门（12-08 评审 M-20：L2 的判分调用只应花在批准过的题集上；手工试跑才用）")
    a = ap.parse_args()
    if a.report_only:
        report(a.target)
        return 0
    # 批准门（12-08 评审 M-20）：手工直调此前没有任何门，冒烟用草稿题集也会花判分调用。
    ap_file = c.approved_file()
    if not a.allow_unapproved:
        if not ap_file:
            sys.exit("题集未批准（~/kb-eval/questions/APPROVED 缺失/失效/过期）——L2 会花判分模型调用，"
                     "不经批准不跑；确要手工试跑加 --allow-unapproved。")
        if os.path.abspath(a.target) != os.path.abspath(ap_file):
            sys.exit(f"目标不是批准版题集（批准版={ap_file}）；确要跑别的题集加 --allow-unapproved。")
    arms = tuple(x.strip() for x in a.arms.split(",") if x.strip() in ARMS)
    out = a.out or os.path.join(c.HOME, "runs", "l2-" + time.strftime("%Y%m%d-%H%M%S"))
    return run(a.target, out, arms, a.limit, a.reuse, a.deadline_at)


if __name__ == "__main__":
    sys.exit(main())
