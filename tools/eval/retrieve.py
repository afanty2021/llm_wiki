#!/usr/bin/env python3
"""取材单元（只读）。

R 线 RawIndex：原文层索引上的 BM25 + 向量 RRF 检索（基线；索引由 build_raw_index.py 建）。
W 线 retrieve_w：生产搜索接口原样（limit=5 + rerank=false，即 MCP llm_wiki_search 的形态）→ 逐页读，
                但每页只给前 3,500 字——这是与 R 线等阅读量的对照设定，不是生产口径。
WF 线 retrieve_wf：同一批页整页给，单页上限 120KB——这才是 MCP llm_wiki_read_file 的口径
                （mcp-server/src/training.ts MAX_TEXT_BYTES；页读不到时回落读盘上的源文件，同 MCP 的回落规则）。
W20：同一接口取 limit=20，只看候选池（L1 用来区分「没检回」与「检回了但排在 5 名之外」）。
"""
import os
import sys
import urllib.error

import numpy as np

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import common as c
from build_raw_index import B, K1, tokenize

RRF_K = 60.0
CONTEXT_CAP = 9000        # R 线与等预算 W 线共用的上下文字符上限
R_TOP_K = 14              # R 线取前 14 块（≈4.4K 字符，贴近 W 线 5 页的常见体量）
W_LIMIT = 5
W_PER_PAGE_CAP = 3500     # 等预算 W 线的单页截断——评测的预算设定，不是生产口径（生产读整页，见 WF）
WF_PER_PAGE_BYTES = 120_000   # WF 线：生产 MCP llm_wiki_read_file 的单页上限（按 UTF-8 字节计）
WF_TOTAL_CAP = 200_000    # WF 线只留一道防跑飞的总闸（实测 5 页最大约 9.6 万字，不会触发）
CAND = 100


class RawIndex:
    def __init__(self, path=None):
        self.path = path or os.environ.get("EVAL_RAW_INDEX") or os.path.join(c.HOME, "index", "raw", "v1")
        meta = c.load_json(os.path.join(self.path, "meta.json"))
        if not meta or not meta.get("complete"):
            raise RuntimeError(f"R 线索引不存在或未建完：{self.path}（先跑 build_raw_index.py）")
        self.meta = meta
        self.chunks = c.read_jsonl(os.path.join(self.path, "chunks.jsonl"))
        self.emb = np.load(os.path.join(self.path, "emb.npy"), mmap_mode="r")
        self.norm = np.linalg.norm(self.emb, axis=1).astype(np.float32)
        p = np.load(os.path.join(self.path, "postings.npz"))
        self.p_tid, self.p_doc, self.p_tf, self.p_dl = p["tid"], p["doc"], p["tf"], p["dl"]
        self.starts = np.append(p["starts"], len(self.p_tid))
        self.term_id = {t: i for i, t in enumerate(open(os.path.join(self.path, "terms.txt"), encoding="utf-8").read().split("\n"))}
        files = sorted({r["file"] for r in self.chunks})
        self.file_id = {f: i for i, f in enumerate(files)}
        self.doc_file = np.asarray([self.file_id[r["file"]] for r in self.chunks], dtype=np.int32)
        self.avgdl = float(self.p_dl.mean())
        self.n = len(self.chunks)

    def _keyword(self, query):
        s = np.zeros(self.n, np.float32)
        n = self.n
        for tok in set(tokenize(query)):
            tid = self.term_id.get(tok)
            if tid is None:
                continue
            lo, hi = int(self.starts[tid]), int(self.starts[tid + 1])
            docs, tf = self.p_doc[lo:hi], self.p_tf[lo:hi]
            idf = np.log(1 + (n - (hi - lo) + 0.5) / ((hi - lo) + 0.5))
            tf = tf.astype(np.float32)
            s[docs] += (idf * tf * (K1 + 1) / (tf + K1 * (1 - B + B * self.p_dl[docs] / self.avgdl))).astype(np.float32)
        return s

    def search(self, query, top_k=R_TOP_K, files=None, cand=CAND):
        """→ [(doc_id, rrf, 向量名次或 None, 关键词名次或 None)]；files 给定时只在那些原文文件里检。"""
        qv = np.asarray(c.embed([query])[0], dtype=np.float32)
        vs = self.emb @ (qv / np.linalg.norm(qv)) / self.norm
        ks = self._keyword(query)
        if files is not None:
            keep = np.isin(self.doc_file, [self.file_id[f] for f in files if f in self.file_id])
            if not keep.any():
                return []
            vs, ks = np.where(keep, vs, -np.inf), np.where(keep, ks, -np.inf)
        out = np.zeros(self.n, np.float64)
        ranks = {}
        for kind, score in (("v", vs), ("k", ks)):
            top = np.argpartition(-score, min(cand, self.n - 1))[:cand]
            top = top[np.isfinite(score[top]) & (score[top] > 0)]
            order = top[np.argsort(-score[top], kind="stable")]
            for r, d in enumerate(order):
                out[d] += 1.0 / (RRF_K + r + 1)
                ranks.setdefault(int(d), {})[kind] = r + 1
        best = np.argsort(-out)[:top_k]
        return [(int(d), float(out[d]), ranks[int(d)].get("v"), ranks[int(d)].get("k"))
                for d in best if out[d] > 0]

    def doc(self, d):
        r = self.chunks[d]
        return {"ref": None, "path": r["file"], "title": r["heading"] or r["file"], "text": r["text"],
                "start": r["start"], "kind": "raw_chunk"}


def retrieve_r(idx, question, top_k=R_TOP_K, cap=CONTEXT_CAP):
    docs, used = [], 0
    for d, rrf, vr, kr in idx.search(question, top_k=top_k):
        doc = idx.doc(d)
        if used + len(doc["text"]) > cap and docs:
            break
        doc.update(ref=len(docs) + 1, rrf=rrf, vrank=vr, krank=kr, chunk=d)
        docs.append(doc)
        used += len(doc["text"])
    return {"arm": "R", "docs": docs, "chars": used}


def _read_text(path):
    """页读不到（404 等）时回落读盘上的源文件——与 MCP llm_wiki_read_file 的回落规则一致。"""
    try:
        page = c.read_page(path)
        return {"path": path, "title": page.get("title") or path, "text": page.get("content") or "",
                "sources": page.get("sources") or [], "kind": "page"}
    except urllib.error.HTTPError as e:
        if e.code != 404:
            raise
    local = os.path.join(c.KB, path)
    if os.path.isfile(local):
        return {"path": path, "title": os.path.basename(path), "kind": "source_file",
                "sources": [path], "text": open(local, encoding="utf-8", errors="replace").read()}
    return {"path": path, "title": path, "text": "", "sources": [], "kind": "missing"}


def truncate_bytes(text, max_bytes):
    """MCP `truncateText` 的逐字移植（training.ts）：按 UTF-8 字节截，截了就在末尾加一行说明。→ (文本, 是否截断)"""
    total = len(text.encode("utf-8"))
    if total <= max_bytes:
        return text, False
    out, used = [], 0
    for ch in text:
        size = len(ch.encode("utf-8"))
        if used + size > max_bytes:
            break
        out.append(ch)
        used += size
    return f"{''.join(out)}\n\n[truncated: {total - used} bytes omitted]", True


def retrieve_w(question, limit=W_LIMIT, cap=CONTEXT_CAP, per_page_cap=W_PER_PAGE_CAP):
    """等预算 W 线：每页只取前 per_page_cap 字、总量不超 cap。"""
    return _retrieve_pages("W", question, limit, cap, lambda t: (t[:per_page_cap], len(t) > per_page_cap))


def retrieve_wf(question, limit=W_LIMIT, cap=WF_TOTAL_CAP, results=None):
    """整页 W 线（生产口径）：页整篇给，单页只受 120KB 上限截断。
    results 给定时不再打搜索接口——直接用 W 线检回的同一批页，两线只差「读多深」。"""
    return _retrieve_pages("WF", question, limit, cap, lambda t: truncate_bytes(t, WF_PER_PAGE_BYTES), results)


def _retrieve_pages(arm, question, limit, cap, cut, results=None):
    resp = {"results": results} if results is not None else c.search(question, limit=limit, rerank=False)
    docs, used = [], 0
    for r in resp["results"]:
        page = _read_text(r["path"])
        text, truncated = cut(page["text"])
        if used + len(text) > cap and docs:
            break
        docs.append({"ref": len(docs) + 1, "path": r["path"], "title": page["title"], "text": text,
                     "truncated": truncated, "sources": page["sources"],
                     "kind": page["kind"], "score": r.get("score")})
        used += len(text)
    return {"arm": arm, "mode": resp.get("mode"), "results": resp["results"], "docs": docs, "chars": used,
            "token_hits": resp.get("token_hits"), "vector_hits": resp.get("vector_hits")}
