#!/usr/bin/env python3
"""R 线索引（评测专用基线，仓外 ~/kb-eval/index/raw/）：原文层切块 → bge-m3 向量 + 字符二元组 BM25。

- 切块 = src-server services/chunking.rs::chunk_for_embedding 的逐行移植（384/64 字符），
  保证两线的检索单元粒度一致。
- 关键词路 = BM25（CJK 二元组 + 英文整词，小标题词 ×2 权重），是对服务端关键词路的近似，不是复刻。
- 向量路与服务端同一个 embedding 模型（omlx bge-m3），融合同样用 RRF（K=60）。
- 只读 kb-storage 与 omlx；产物不进 PG、不进仓。

用法：python3 tools/eval/build_raw_index.py [--limit-files N] [--batch 64] [--out ~/kb-eval/index/raw/<name>]
产物：chunks.jsonl / emb.npy / postings.npz / terms.txt / meta.json；嵌入进度逐批落盘，中断后重跑自动续。
"""
import argparse
import os
import re
import sys
import time
from array import array
from collections import Counter

import numpy as np

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import common as c

SENT_END = "。.!?！？\n"
HEAD_RE = re.compile(r"^#{1,4} (.*)$", re.M)
WORD_RE = re.compile(r"[A-Za-z0-9][A-Za-z0-9'’\-]+")
CJK_RE = re.compile(r"[\u3400-\u9fff]")
K1, B = 1.5, 0.75


def split_long_chars(chars, chunk_size):
    """超长段落按句子边界硬拆（移植 Rust 同名函数）。返回 [(片段, 片段在段内的起始字符下标)]。"""
    out, buf, buf_start, cur_start = [], [], 0, 0
    for i, ch in enumerate(chars):
        if ch not in SENT_END:
            continue
        cur, slen = chars[cur_start:i + 1], i + 1 - cur_start
        if slen > chunk_size:
            if buf:
                out.append(("".join(buf), buf_start))
            s = 0
            while s < slen:
                out.append(("".join(cur[s:s + chunk_size]), cur_start + s))
                s += chunk_size
            buf = []
        elif len(buf) + slen + 1 > chunk_size:
            if buf:
                out.append(("".join(buf), buf_start))
            buf, buf_start = list(cur), cur_start
        else:
            if not buf:
                buf_start = cur_start  # buf 空转非空时必须落起点（M-16：硬拆重置 buf 后此处拿的是陈旧 buf_start）
            else:
                buf.append(" ")
            buf.extend(cur)
        cur_start = i + 1
    cur, slen = chars[cur_start:], len(chars) - cur_start
    if slen:
        if slen > chunk_size:
            if buf:
                out.append(("".join(buf), buf_start))
            s = 0
            while s < slen:
                out.append(("".join(cur[s:s + chunk_size]), cur_start + s))
                s += chunk_size
            buf = []
        elif len(buf) + slen + 1 > chunk_size:
            if buf:
                out.append(("".join(buf), buf_start))
            buf, buf_start = list(cur), cur_start  # M-16：此处原本漏写 buf_start，末尾 flush 会拿陈旧起点
        else:
            if not buf:
                buf_start = cur_start  # 同上（尾段）
            else:
                buf.append(" ")
            buf.extend(cur)
    if buf:
        out.append(("".join(buf), buf_start))
    return out


def chunks_with_offsets(text, chunk_size=c.CHUNK_SIZE, overlap=c.CHUNK_OVERLAP):
    """→ [(块文本, 块首段落在原文中的起始下标)]；块文本与 Rust 版逐字一致（下标是我们额外要的）。"""
    text = text.strip()
    if not text or chunk_size == 0:
        return []
    overlap = min(overlap, max(chunk_size - 1, 0))
    paras, cursor = [], 0
    for raw in text.split("\n\n"):
        p = raw.strip()
        if not p:
            continue
        i = text.find(p, cursor)
        cursor = i + len(p)
        paras.append((p, i))
    packed, buf, buf_start = [], "", -1
    for para, start in paras:
        if len(para) > chunk_size:
            if buf:
                packed.append((buf, buf_start))
            packed += [(piece, start + off) for piece, off in split_long_chars(list(para), chunk_size)]
            buf, buf_start = "", -1
        elif len(buf) + len(para) + 2 > chunk_size:
            if buf:
                packed.append((buf, buf_start))
            buf, buf_start = para, start
        else:
            buf = para if not buf else buf + "\n\n" + para
            buf_start = start if buf_start < 0 else buf_start
    if buf:
        packed.append((buf, buf_start))
    if overlap == 0 or len(packed) <= 1:
        return packed
    return [packed[0]] + [(packed[i - 1][0][-overlap:] + t, s)
                          for i, (t, s) in enumerate(packed) if i > 0]


def heading_at(heads, pos):
    best = ""
    for h, hp in heads:
        if hp > pos:
            break
        best = h
    return best


def tokenize(s):
    """CJK 相邻二元组 + 拉丁/数字整词（≥2 字符，小写）。"""
    toks = [w.lower() for w in WORD_RE.findall(s) if len(w) >= 2]
    prev = ""
    for ch in s:
        if CJK_RE.match(ch):
            if prev:
                toks.append(prev + ch)
            prev = ch
        else:
            prev = ""
    return toks


def chunk_all(files):
    rows = []
    for rel in files:
        text = open(os.path.join(c.KB, rel), encoding="utf-8", errors="replace").read()
        heads = [(m.group(1).strip(), m.start()) for m in HEAD_RE.finditer(text)]
        for piece, start in chunks_with_offsets(text):
            rows.append({"file": rel, "start": start, "end": start + len(piece),
                         "heading": heading_at(heads, start), "text": piece})
    return rows


def embed_all(rows, out, batch):
    """逐批嵌入并落盘；进度记在 progress 文件，重跑自动续。"""
    new = not os.path.isfile(os.path.join(out, "progress.json"))
    emb = np.lib.format.open_memmap(os.path.join(out, "emb.npy"), mode="w+" if new else "r+",
                                    dtype=np.float32, shape=(len(rows), 1024))
    prog = os.path.join(out, "progress.json")
    done = 0 if new else c.load_json(prog, {}).get("embedded", 0)
    t0 = time.time()
    for i in range(done, len(rows), batch):
        texts = [r["text"] for r in rows[i:i + batch]]
        emb[i:i + len(texts)] = np.asarray(c.embed(texts), dtype=np.float32)
        done = i + len(texts)
        if (i // batch) % 20 == 0:
            emb.flush()
            c.save_json(prog, {"embedded": done})
            print(f"[index] 嵌入 {done}/{len(rows)}（{done / max(time.time() - t0, 1e-6):.0f} 块/秒）", flush=True)
    emb.flush()
    c.save_json(prog, {"embedded": done})
    return emb


def build_postings(rows, out):
    """倒排：按词 id 排序的 (term_id, doc_id, tf) 三列 + 各词切片起点。"""
    # 用 array 紧凑存（Python int 列表存千万级条目会吃掉几个 GB）；tf 封顶 255——BM25 在 tf 上本来就饱和
    tid_of = {}
    a_tid, a_doc, a_tf, dls = array("i"), array("i"), array("B"), array("i")
    for doc, r in enumerate(rows):
        toks = tokenize(r["heading"]) * 2 + tokenize(r["text"])
        dls.append(len(toks))
        for term, tf in Counter(toks).items():
            a_tid.append(tid_of.setdefault(term, len(tid_of)))
            a_doc.append(doc)
            a_tf.append(min(tf, 255))
    n = len(a_tid)
    a_tid, a_doc, a_tf = (np.frombuffer(x, dtype=np.int32 if x is not a_tf else np.uint8).copy() for x in (a_tid, a_doc, a_tf))
    assert len(a_tid) == n
    order = np.argsort(a_tid, kind="stable")
    a_tid, a_doc, a_tf = a_tid[order], a_doc[order], a_tf[order]
    uniq, starts = np.unique(a_tid, return_index=True)
    terms = sorted(tid_of, key=tid_of.get)
    assert uniq.tolist() == list(range(len(terms))), "词表 id 不连续"
    dl = np.frombuffer(dls, dtype=np.int32).astype(np.float32)
    np.savez(os.path.join(out, "postings.npz"), tid=a_tid, doc=a_doc, tf=a_tf, starts=starts, dl=dl)
    with open(os.path.join(out, "terms.txt"), "w", encoding="utf-8") as f:
        f.write("\n".join(terms))
    return len(terms), len(a_tid)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--limit-files", type=int, default=0, help="只处理前 N 个文件（冒烟用）")
    ap.add_argument("--batch", type=int, default=64)
    ap.add_argument("--out", default=None)
    a = ap.parse_args()
    files = c.raw_files()
    out = a.out or os.path.join(c.HOME, "index", "raw", f"smoke{a.limit_files}" if a.limit_files else "v1")
    if c.load_json(os.path.join(out, "meta.json"), {}).get("complete"):
        print(f"[index] 已有完整索引 {out}")
        return 0
    os.makedirs(out, exist_ok=True)
    t0 = time.time()
    picked = files[:a.limit_files] if a.limit_files else files
    rows = chunk_all(picked)
    c.write_jsonl(os.path.join(out, "chunks.jsonl"), rows)
    print(f"[index] 切块 {len(picked)} 文件 → {len(rows)} 块（{time.time() - t0:.0f}s）", flush=True)
    emb = embed_all(rows, out, a.batch)
    zero_rows = int((np.abs(emb).sum(axis=1) == 0).sum())
    if zero_rows:
        raise SystemExit(f"[index] 有 {zero_rows} 块向量为全零——嵌入未完成")
    t1 = time.time()
    n_terms, n_post = build_postings(rows, out)
    c.save_json(os.path.join(out, "meta.json"), {
        "complete": True, "built_at": c.now(), "files": len(picked), "chunks": len(rows),
        "terms": n_terms, "postings": n_post, "chunk_size": c.CHUNK_SIZE, "overlap": c.CHUNK_OVERLAP,
        "emb_model": c.EMB_MODEL, "raw_fingerprint": c.raw_fingerprint(),
        "embed_seconds": round(t1 - t0), "postings_seconds": round(time.time() - t1)})
    print(f"[index] 完成：{len(rows)} 块 / {n_terms} 词 / {n_post} 倒排项，倒排 {time.time() - t1:.0f}s → {out}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
