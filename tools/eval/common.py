"""评测 harness 公共件：配置、令牌、HTTP、落盘、KB 指纹。

约定：
  - 对生产的调用面不发写语句：只调 search / page 读 / files 读，PG 只发 SELECT（psql() 有语句闸
    + 会话级只读兜底）；不写 kb-storage、dist。登录会在评测账号名下落 refresh_tokens 行（7 天过期，
    收尾 logout() 吊销，见下）——「不碰生产」的准确说法见本段，不再写「不写 PG」。
  - 产物落 ~/kb-eval/（仓外，不进公开仓——题集含教师课例与 ECE 引文）。
  - 令牌：环境变量 WIKI_TOKEN 优先；缺省用**专用评测账号**（~/kb-eval/auth.json，0600）登录
    /auth/login——登录会在 refresh_tokens 落一行（评测账号名下的，与生产/工具账号分离）。
    2026-12-08 起不再静默回落 tools/wiki-cleanup.py 的 login_default()（svc-transcriber）：
    那曾让共享工具账号名下积了 36 行未吊销令牌——实为两天内交互与自动化运行合计
    （12-07 评审 I-2 / D2，12-08 已清账）。父进程取一次令牌经 run_night 的 stage() 下发，
    子进程复用；批尾 logout() 把这行 refresh_tokens 吊销。
  - LLM 钥与通道同 Hermes 主 profile（ZAI_API_KEY + zai-coding-cn）：**与生产共用同一把钥和
    同一 5 小时额度窗**（真要独立钥，入口是给评测进程设 ZAI_API_KEY——仓内没有 EVAL_* 钥变量）；
    预算按调用次数计（MAX_LLM_CALLS）。
  - 所有对 src-server 的请求带 X-Wiki-Client: eval——查询日志（L3）上线后据此把评测流量排除。
"""
import hashlib, json, os, re, subprocess, time, urllib.error, urllib.parse, urllib.request

HOME = os.path.expanduser("~/kb-eval")
KB = os.path.expanduser("~/kb-storage/teams/916/projects/614")
PROJECT_ID = int(os.environ.get("EVAL_PROJECT_ID", "614"))
API = os.environ.get("WIKI_API", "http://127.0.0.1:8080")
OMLX = os.environ.get("EVAL_OMLX_API", "http://127.0.0.1:8001/v1")
EMB_MODEL = os.environ.get("EVAL_EMB_MODEL", "bge-m3-mlx-fp16")
CHUNK_SIZE, CHUNK_OVERLAP = 384, 64
CLIENT_TAG = "eval"
REPO = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
WRITE_RE = re.compile(r"\b(insert|update|delete|drop|alter|create|truncate|grant|copy|vacuum|reindex)\b", re.I)
# 会话级只读兜底（12-08 评审 M-12）：语句黑名单挡住数据修改语句与数据修改 CTE；黑名单管不住的
# 函数式写入交给 PG 会话的 read_only——但兜底只拒 DDL / 大对象导入这一类（12-08 只读探针实测：
# set_config、pg_read_file、txid_current 在只读会话**仍放行**，且库账号是超级用户）。这道闸防手滑，
# 不是安全边界。
PSQL = ["docker", "exec", "-i", "-e", "PGOPTIONS=-c default_transaction_read_only=on",
        "src-server-postgres-1", "psql", "-U", "llmwiki", "-d", "llmwiki",
        "-At", "-F", "\t", "-v", "ON_ERROR_STOP=1"]

_token = None
_refresh_token = None


def token():
    global _token
    if _token:
        return _token
    _token = os.environ.get("WIKI_TOKEN")
    if not _token:
        _token = _login_eval_account()
    return _token


def token_or_none():
    """已取到的令牌（不触发登录）；run_night 用它把令牌下发给阶段子进程复用（每晚一行 refresh_tokens）。"""
    return _token


def logout():
    """收尾吊销：把本进程登录产生的 refresh_tokens 行置 revoked（12-08 复审 N-5 后半）。

    只吊销**本进程登录**的那行——外部注入的 WIKI_TOKEN 没有对应 refresh_token，不动。
    best-effort：失败返回 False，不影响跑批结果。"""
    global _token, _refresh_token
    rt, tok = _refresh_token, _token
    _token = _refresh_token = None
    if not (tok and rt) or tok == os.environ.get("WIKI_TOKEN"):
        return False
    try:
        req = urllib.request.Request(API + "/api/v1/auth/logout",
                                     data=json.dumps({"refresh_token": rt}).encode(),
                                     headers={"Authorization": "Bearer " + tok, "Content-Type": "application/json"},
                                     method="POST")
        with urllib.request.urlopen(req, timeout=15) as r:
            return r.status == 200
    except Exception:  # noqa: BLE001 — 收尾不拦结果
        return False


def _login_eval_account():
    """专用评测账号登录（~/kb-eval/auth.json，0600：{"username", "password"}）。

    2026-12-08 起：缺凭证是**硬停**而不是回落——旧路径静默走 wiki-cleanup 的
    login_default()（共享工具账号 svc-transcriber），每进程一笔 refresh_tokens，
    两天内交互与自动化运行合计积了 36 行（12-07 评审 I-2；夜间自动化其实只有两笔）。
    登录响应里的 refresh_token 留给 logout() 收尾吊销。
    """
    path = os.path.expanduser("~/kb-eval/auth.json")
    if not os.path.isfile(path):
        raise RuntimeError(
            "没有评测凭证：设 WIKI_TOKEN 环境变量，或在 ~/kb-eval/auth.json 放 "
            '{"username", "password"}（专用评测账号，权限 0600）；缺省不再回落共享'
            "工具账号的 login_default()。")
    with open(path, encoding="utf-8") as f:
        cred = json.load(f)
    user, pw = cred.get("username"), cred.get("password")
    if not (user and pw):
        raise RuntimeError("~/kb-eval/auth.json 缺 username 或 password 字段")
    req = urllib.request.Request(API + "/api/v1/auth/login",
                                 data=json.dumps({"username": user, "password": pw}).encode(),
                                 headers={"Content-Type": "application/json"}, method="POST")
    with urllib.request.urlopen(req, timeout=15) as r:
        d = json.loads(r.read().decode())
    tok = d.get("access_token")
    if not tok:
        raise RuntimeError("评测账号登录响应缺 access_token")
    global _refresh_token
    _refresh_token = d.get("refresh_token")
    return tok


def http(method, url, params=None, body=None, headers=None, timeout=120):
    if params:
        url += ("&" if "?" in url else "?") + urllib.parse.urlencode(params)
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(url, data=data, method=method)
    for k, v in (headers or {}).items():
        req.add_header(k, v)
    if data is not None:
        req.add_header("Content-Type", "application/json")
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return json.loads(r.read().decode())


def api_get(path, params=None, timeout=120):
    h = {"Authorization": "Bearer " + token(), "X-Wiki-Client": CLIENT_TAG}
    return http("GET", API + path, params=params, headers=h, timeout=timeout)


def search(query, limit=5, rerank=False, timeout=120):
    """生产搜索接口原样（MCP llm_wiki_search 的形态 = limit 5 + rerank=false）。"""
    return api_get("/api/v1/search", {"project_id": PROJECT_ID, "query": query, "limit": limit,
                                      "rerank": "true" if rerank else "false"}, timeout=timeout)


def read_page(path, timeout=60):
    return api_get(f"/api/v1/projects/{PROJECT_ID}/page", {"path": path}, timeout=timeout)


def omlx_key():
    """omlx 钥：环境变量优先；缺省从 Hermes 主 profile 的 .env 取变量名（不回显）。"""
    key = os.environ.get("OMLX_KEY")
    if not key:
        env = os.path.expanduser("~/.hermes/.env")
        if os.path.isfile(env):
            for ln in open(env, encoding="utf-8"):
                if ln.startswith("OMLX_KEY="):
                    key = ln.split("=", 1)[1].strip().strip('"').strip("'")
    if not key:
        raise RuntimeError("找不到 OMLX_KEY（环境变量或 ~/.hermes/.env）")
    return key


def embed(texts, timeout=300, retries=4):
    body = {"model": EMB_MODEL, "input": texts}
    err = None
    for i in range(retries):
        try:
            req = urllib.request.Request(OMLX + "/embeddings", data=json.dumps(body).encode(), method="POST")
            req.add_header("Authorization", "Bearer " + omlx_key())
            req.add_header("Content-Type", "application/json")
            with urllib.request.urlopen(req, timeout=timeout) as r:
                d = json.loads(r.read().decode())
            return [item["embedding"] for item in d["data"]]
        except (urllib.error.URLError, OSError, KeyError, ValueError) as e:
            err = e
            time.sleep(2 ** i)
    raise RuntimeError(f"omlx embeddings 失败 {retries} 次: {err}")


def psql(sql):
    """只读 SQL（调用方自律：只写 SELECT；PG 会话另带 default_transaction_read_only 兜底）。
    返回按行切分、按 \t 切分的二维表。"""
    head = sql.lstrip().upper()
    # 只允许只读语句：SELECT 或 WITH … SELECT；带任何写关键字的（含数据修改 CTE）一律拒绝
    if not (head.startswith("SELECT") or head.startswith("WITH")) or WRITE_RE.search(sql):
        raise ValueError("psql() 只允许只读的 SELECT / WITH…SELECT")
    run = subprocess.run(PSQL, input=sql.encode(), capture_output=True)
    if run.returncode != 0:
        raise RuntimeError(f"psql 失败: {run.stderr.decode().strip()[:400]}")
    return [ln.split("\t") for ln in run.stdout.decode().splitlines() if ln]


def approved_file():
    """批准标记（~/kb-eval/questions/APPROVED：{"file", "sha", "until"?}）。
    文件在、哈希对、可选的 until（ISO 日期）未过 → 返回批准版题集路径，否则 None。
    until 过期视同未批准（12-08 评审 M-20：批准要有截止时间的语义支持）；
    until 写法不合法同样视同未批准（12-08 复审 Info 6：字典序比较认不出 2026/12/31 这类写法）。"""
    ap = load_json(os.path.join(HOME, "questions", "APPROVED"))
    if not ap:
        return None
    u = str(ap.get("until") or "")
    if u:
        try:
            time.strptime(u, "%Y-%m-%d")
        except ValueError:
            return None
        if u < time.strftime("%Y-%m-%d"):
            return None
    f = ap.get("file", "")
    return f if os.path.isfile(f) and sha_file(f) == ap.get("sha") else None


def kb_fingerprint():
    """KB 指纹：题集批准与跑批之间 KB 是否变过，靠它对账。"""
    rows = psql(
        "SELECT (SELECT count(*) FROM wiki_pages WHERE project_id=%d), "
        "(SELECT coalesce(max(updated_at)::text,'') FROM wiki_pages WHERE project_id=%d), "
        "(SELECT count(*) FROM embeddings WHERE project_id=%d), "
        "(SELECT count(*) FROM ingested_files WHERE project_id=%d), "
        "(SELECT coalesce(max(ingested_at)::text,'') FROM ingested_files WHERE project_id=%d)"
        % ((PROJECT_ID,) * 5))
    pages, max_upd, chunks, files, max_created = rows[0]
    d = {"pages": int(pages), "max_updated_at": max_upd, "chunks": int(chunks),
         "ingested_files": int(files), "max_ingested_at": max_created}
    d["sha"] = hashlib.sha256(json.dumps(d, sort_keys=True).encode()).hexdigest()[:12]
    return d


def raw_fingerprint():
    """原文层指纹：文件数 + 总字符数 + 各文件大小/名称的摘要（不读内容哈希，秒级）。"""
    h, n, total = hashlib.sha256(), 0, 0
    for rel in raw_files():
        p = os.path.join(KB, rel)
        st = os.stat(p)
        n += 1
        total += st.st_size
        h.update(f"{rel}\0{st.st_size}\0".encode())
    return {"files": n, "bytes": total, "sha": h.hexdigest()[:12]}


def raw_files():
    """原文层全部 .md（相对工程根）：书章 raw/sources/<book>/、转写与 clip sources/。"""
    out = []
    for root in ("raw/sources", "sources/transcripts", "sources/clips"):
        base = os.path.join(KB, root)
        for dp, _, fns in os.walk(base):
            for f in sorted(fns):
                if f.endswith(".md"):
                    out.append(os.path.relpath(os.path.join(dp, f), KB))
    return sorted(out)


def sha_text(s):
    return hashlib.sha256(s.encode()).hexdigest()[:12]


def sha_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for blk in iter(lambda: f.read(1 << 20), b""):
            h.update(blk)
    return h.hexdigest()[:12]


def read_jsonl(path):
    return [json.loads(ln) for ln in open(path, encoding="utf-8") if ln.strip()]


def write_jsonl(path, rows):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8") as f:
        for r in rows:
            f.write(json.dumps(r, ensure_ascii=False) + "\n")


def append_jsonl(path, row):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "a", encoding="utf-8") as f:
        f.write(json.dumps(row, ensure_ascii=False) + "\n")


def load_json(path, default=None):
    return json.load(open(path, encoding="utf-8")) if os.path.isfile(path) else default


def save_json(path, obj):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    tmp = path + ".tmp"
    open(tmp, "w", encoding="utf-8").write(json.dumps(obj, ensure_ascii=False, indent=1, sort_keys=True))
    os.replace(tmp, path)


def now():
    return time.strftime("%Y-%m-%dT%H:%M:%S%z")


# ───────────── LLM 调用（L2 用） ─────────────
# 作答模型 = 生产 W 线实际使用的 Hermes 主模型；判分模型须不同于作答模型。
# 钥与通道同 Hermes 主 profile：ZAI_API_KEY（环境变量或 ~/.hermes/.env，不回显）+ zai-coding-cn 端点。
ZAI_BASE = os.environ.get("EVAL_LLM_BASE_URL", "https://open.bigmodel.cn/api/coding/paas/v4")
ANSWER_MODEL = os.environ.get("EVAL_ANSWER_MODEL", "glm-5.3-flash")
JUDGE_MODEL = os.environ.get("EVAL_JUDGE_MODEL", "glm-5.4")
MAX_LLM_CALLS = int(os.environ.get("EVAL_MAX_LLM_CALLS", "600"))


class QuotaExhausted(RuntimeError):
    """zai 1308：5 小时窗额度用尽——调用方必须停机保留断点，不要重试。"""


class LlmError(RuntimeError):
    pass


def zai_key():
    key = os.environ.get("ZAI_API_KEY")
    if not key:
        env = os.path.expanduser("~/.hermes/.env")
        if os.path.isfile(env):
            for ln in open(env, encoding="utf-8"):
                if ln.startswith("ZAI_API_KEY="):
                    key = ln.split("=", 1)[1].strip().strip('"').strip("'")
    if not key:
        raise LlmError("找不到 ZAI_API_KEY（环境变量或 ~/.hermes/.env）")
    return key


THINKING = os.environ.get("EVAL_THINKING", "disabled")   # glm-5.3-flash 默认开 thinking：推理 token 全算输出且会挤空正文


class BudgetExhausted(RuntimeError):
    """LLM 调用次数达到预算——停机保留断点。"""


def llm_chat(model, messages, temperature=0.2, max_tokens=1024, retries=6, timeout=180, spend=None):
    """OpenAI 兼容的非流式调用。→ {text, prompt_tokens, completion_tokens, reasoning_tokens, latency_s, model}。

    thinking 默认关（EVAL_THINKING=enabled 打开，此时请把 max_tokens 给足）——与教师 profile 的
    reasoning_effort: none 对齐。spend 是计数回调，每次真实发出的调用前调用一次（用于总预算）。
    1302（限速）指数退避重试；1308（额度用尽）立刻抛 QuotaExhausted；其它错误重试 retries 次后抛 LlmError。
    """
    body = {"model": model, "messages": messages, "temperature": temperature, "max_tokens": max_tokens,
            "thinking": {"type": "enabled" if THINKING == "enabled" else "disabled"}}
    err = None
    for attempt in range(retries):
        if spend:
            spend()
        t0 = time.time()
        req = urllib.request.Request(ZAI_BASE + "/chat/completions", data=json.dumps(body).encode(), method="POST")
        req.add_header("Authorization", "Bearer " + zai_key())
        req.add_header("Content-Type", "application/json")
        try:
            with urllib.request.urlopen(req, timeout=timeout) as r:
                d = json.loads(r.read().decode())
            usage = d.get("usage") or {}
            return {"text": (d.get("choices") or [{}])[0].get("message", {}).get("content") or "",
                    "finish": (d.get("choices") or [{}])[0].get("finish_reason"),
                    "prompt_tokens": usage.get("prompt_tokens", 0), "completion_tokens": usage.get("completion_tokens", 0),
                    "reasoning_tokens": (usage.get("completion_tokens_details") or {}).get("reasoning_tokens", 0),
                    "latency_s": round(time.time() - t0, 2), "model": d.get("model", model)}
        except urllib.error.HTTPError as e:
            raw = e.read().decode(errors="replace")
            err = LlmError(f"HTTP {e.code}: {raw[:200]}")
            if e.code == 400 and "thinking" in raw and "thinking" in body:
                body.pop("thinking")      # 模型不认 thinking 参数 → 去掉后重发一次
                continue
            if e.code != 429:
                if attempt + 1 >= retries:
                    raise err
                time.sleep(2 * (attempt + 1))
                continue
            if '"1308"' in raw or "'1308'" in raw or "1308" in raw:
                raise QuotaExhausted("zai 1308 额度用尽: " + raw[:160]) from None
            time.sleep(min(5 * 2 ** attempt, 60))
        except (urllib.error.URLError, OSError, ValueError, KeyError) as e:
            err = LlmError(f"{type(e).__name__}: {e}")
            time.sleep(2 * (attempt + 1))
    raise LlmError(f"重试 {retries} 次仍失败: {err}")


def parse_json_object(text):
    """从模型输出里取第一个完整的 JSON 对象（容忍 ```json 围栏与前后废话）。"""
    s = text[text.find("{"):] if "{" in text else ""
    s = s[:s.rfind("}") + 1] if "}" in s else ""
    return json.loads(s)
