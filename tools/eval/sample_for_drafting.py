#!/usr/bin/env python3
"""出题原料抽样（只读、零 LLM）：从 kb-storage 的原文层抽段落，供起草模型阅读后写题。

三个区块：
  A 单源段落   —— 按书分层、定种子抽陈述性段落（单源事实 / 术语桥接 题的原料）
  B 跨书同主题 —— 给定英文关键词，列出各书命中数并展示命中最多的两本书的段落（跨源综合 题的原料）
  C 未覆盖候选 —— 一批候选术语在原文层的命中数（域内未覆盖 题的原料：零/低命中才可入候选）

只读原文层，不读 wiki 页面正文——题目措辞不能被编译后的页面带偏。
用法：python3 tools/eval/sample_for_drafting.py [--seed 614] [--out ~/kb-eval/draft/samples-<seed>.txt]
"""
import argparse, os, random, re, sys

ROOT = os.path.expanduser("~/kb-storage/teams/916/projects/614/raw/sources")
# 不抽的书：体量过小或非连续正文（PPT 提纲 / 思维导图）
SKIP_BOOKS = {"WSW-Demo-PPT", "LT-Teaching-System-Mindmaps"}
# 陈述性标记：偏向「可出成可核对问题」的段落（定义 / 建议 / 研究结论）
MARKERS = ("means", "refers to", "defined", "should", "research", "studied", "found that",
           "for example", "however", "important", "指的是", "意味着", "建议", "原则", "步骤",
           "研究", "例如", "关键", "认为", "强调")
TOPIC_KEYWORDS = [
    "scaffolding", "extensive reading", "comprehensible input", "error correction",
    "drilling", "learner autonomy", "formative assessment", "phonics", "spelling",
    "grading", "lesson plan", "warm", "listening", "vocabulary", "feedback",
]
UNCOVERED_CANDIDATES = [
    "KET", "PET", "FCE", "雅思", "IELTS", "托福", "TOEFL", "CEFR", "新课标", "核心素养",
    "大单元", "教学评一体化", "CLIL", "TPRS", "content and language integrated",
    "jigsaw", "dictogloss", "CLT", "communicative language teaching", "audio-lingual",
    "grammar-translation", "task-based", "TBLT", "ZPD", "sociocultural", "Vygotsky",
    "metacognitive", "differentiation", "rubric", "portfolio", "peer observation",
    "action research", "lesson study", "code-switching", "translanguaging", "母语",
    "critical thinking", "思辨", "picture book", "绘本", "分级阅读", "reader response",
    "syllabus design", "needs analysis", "young learners", "teenagers", "adult",
    "pronunciation", "phonemic awareness", "phonological", "dictation", "translation",
    "grammar games", "songs", "drama", "role play", "storytelling", "debate",
    "learning styles", "multiple intelligences", "motivation", "anxiety", "habit",
    "homework", "parent", "large class", "mixed ability", "assessment for learning",
    "learning objectives", "Bloom", "backward design", "essential question",
    "curriculum", "textbook evaluation", "materials adaptation", "supplementary",
    "classroom management", "discipline", "pair work", "group work", "individual",
    "silence", "wait time", "questioning", "concept checking", "CCQ", "ICQ",
    "eliciting", "nomination", "monitoring", "rapport", "icebreaker", "lead-in",
]


def paragraphs(text):
    for p in re.split(r"\n\s*\n", text):
        p = p.strip()
        if not p or p[0] in "|<#" or p.startswith("```") or p.startswith("---"):
            continue
        if len(p) < 250 or len(p) > 1600:
            continue
        yield p


def heading_before(text, pos):
    hs = re.findall(r"^#{1,3} .*$", text[:pos], flags=re.M)
    return hs[-1].strip("# ").strip() if hs else "(无标题)"


def book_files():
    out = {}
    for book in sorted(os.listdir(ROOT)):
        d = os.path.join(ROOT, book)
        if book in SKIP_BOOKS or not os.path.isdir(d):
            continue
        files = sorted(os.path.join(d, f) for f in os.listdir(d) if f.endswith(".md"))
        if files:
            out[book] = files
    return out


def section_a(rng, n_books, n_per_book):
    lines = ["# A 单源段落（按书分层抽样）", ""]
    books = book_files()
    chosen = rng.sample(sorted(books), min(n_books, len(books)))
    k = 0
    for book in chosen:
        picked = 0
        for path in rng.sample(books[book], len(books[book])):
            if picked >= n_per_book:
                break
            text = open(path, encoding="utf-8", errors="replace").read()
            paras = list(paragraphs(text))
            good = [p for p in paras if any(mk in p for mk in MARKERS)]
            pool = good or paras
            if not pool:
                continue
            p = rng.choice(pool)
            k += 1
            picked += 1
            rel = os.path.relpath(path, os.path.dirname(os.path.dirname(ROOT)))
            lines += [f"[A{k:02d}] {rel}", f"  H: {heading_before(text, text.find(p))}",
                      re.sub(r"\s+", " ", p)[:650], ""]
    return lines


def section_b():
    lines = ["", "# B 跨书同主题（关键词 → 各书命中数 → 命中最多的两本书的段落）", ""]
    books = book_files()
    corpus = {b: [(p, open(p, encoding="utf-8", errors="replace").read()) for p in fs]
              for b, fs in books.items()}
    for kw in TOPIC_KEYWORDS:
        pat = re.compile(re.escape(kw), re.I)
        counts = {b: sum(len(pat.findall(t)) for _, t in fs) for b, fs in corpus.items()}
        top = sorted(counts.items(), key=lambda kv: -kv[1])[:8]
        lines.append(f"## 「{kw}」  " + ", ".join(f"{b}={c}" for b, c in top if c))
        shown = 0
        for book, _ in top:
            if shown >= 2:
                break
            best = None
            for path, text in corpus[book]:
                for p in paragraphs(text):
                    c = len(pat.findall(p))
                    if c and (best is None or c > best[0]):
                        best = (c, path, text, p)
            if best:
                _, path, text, p = best
                rel = os.path.relpath(path, os.path.dirname(os.path.dirname(ROOT)))
                lines += [f"  - {rel}  H: {heading_before(text, text.find(p))}",
                          "    " + re.sub(r"\s+", " ", p)[:480]]
                shown += 1
        lines.append("")
    return lines


def section_c():
    lines = ["", "# C 未覆盖候选术语在原文层的命中数（书 / 转写）", ""]
    books = book_files()
    texts = [(b, t) for b, fs in books.items() for _, t in
             [(p, open(p, encoding="utf-8", errors="replace").read()) for p in fs]]
    tdir = os.path.join(os.path.dirname(os.path.dirname(ROOT)), "sources", "transcripts")
    transcripts = [open(os.path.join(tdir, f), encoding="utf-8", errors="replace").read()
                   for f in sorted(os.listdir(tdir)) if f.endswith(".md")]
    for term in UNCOVERED_CANDIDATES:
        pat = re.compile(re.escape(term), re.I)
        nb = sum(1 for _, t in texts if pat.search(t))
        nt = sum(1 for t in transcripts if pat.search(t))
        flag = "  <-- 零命中" if nb + nt == 0 else ("  <-- 低命中" if nb + nt <= 3 else "")
        lines.append(f"{term}: 书 {nb} 文件 / 转写 {nt} 文件{flag}")
    return lines


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--seed", type=int, default=614)
    ap.add_argument("--books", type=int, default=22)
    ap.add_argument("--skip-b", action="store_true")
    ap.add_argument("--skip-c", action="store_true")
    ap.add_argument("--out", default=None)
    a = ap.parse_args()
    rng = random.Random(a.seed)
    lines = section_a(rng, a.books, 1)
    if not a.skip_b:
        lines += section_b()
    if not a.skip_c:
        lines += section_c()
    out = a.out or os.path.expanduser(f"~/kb-eval/draft/samples-{a.seed}.txt")
    os.makedirs(os.path.dirname(out), exist_ok=True)
    open(out, "w", encoding="utf-8").write("\n".join(lines) + "\n")
    print(f"[sample] {len(lines)} 行 → {out}")


if __name__ == "__main__":
    sys.exit(main())
