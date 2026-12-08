#!/usr/bin/env python3
"""夜间入口（幂等；23:53 槽位跑的就是它）：L0 预检 → R 线索引 → L1 检索层 → L2 试点（需批准）。

- 每一步先看产物：在且指纹一致就跳过，所以连跑几晚是安全的。
- L2 只在题集批准标记有效（~/kb-eval/questions/APPROVED 与批准版文件哈希一致）时才跑。
- LLM 调用总预算由 L2 脚本自己执行（EVAL_MAX_LLM_CALLS）；这里只管时间闸：默认 200 分钟内必须结束
  （23:53 起跑到 03:13 前，给 04:10 的 cron 留出一小时余量）。
- 对生产只读调用：不写 PG / kb-storage / dist，不重启任何服务，不跑 cargo / npm。钥匙口径见
  common.py 头注——wiki 令牌走专用评测账号（~/kb-eval/auth.json，登录在它名下落 refresh_tokens
  行）；LLM 与生产共用 ZAI_API_KEY 和同一 5 小时额度窗。

用法：python3 tools/eval/run_night.py [--dry-run] [--skip-index] [--skip-l1] [--skip-l2]
      python3 tools/eval/run_night.py --wait        # 接回最近一次后台批跑，等它结束并打印日志尾部
"""
import argparse
import os
import subprocess
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import common as c

HERE = os.path.dirname(os.path.abspath(__file__))
STATE = os.path.join(c.HOME, "state", "night.json")
PID = os.path.join(c.HOME, "state", "night.pid.json")
LOG_DIR = os.path.join(c.HOME, "logs")
# 索引目录固定为 v1；EVAL_INDEX_DIR / EVAL_RAW_INDEX 只用于拿小索引演练流程
IDX = os.environ.get("EVAL_INDEX_DIR") or os.path.join(c.HOME, "index", "raw", "v1")
QDIR = os.path.join(c.HOME, "questions")
# 各阶段开跑前至少要剩多少分钟（按冒烟实测：嵌入约 85 块/秒，10.5 万块 ≈ 20 分钟）
NEED_MIN = {"index": 45, "l1": 20, "l2": 75}


class Log:
    """只打 stdout：子进程的 stdout 被启动器重定向进日志文件，--wait 再去读那个文件。"""
    def __call__(self, msg):
        print(f"[{time.strftime('%H:%M:%S')}] {msg}", flush=True)


def stage(log, script, args=(), env=None):
    """子进程跑一个阶段脚本，输出同时进日志；返回退出码。env 为追加的环境变量。"""
    cmd = [sys.executable, os.path.join(HERE, script), *args]
    log("$ " + " ".join(cmd[1:]))
    p = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
                         env={**os.environ, "EVAL_RAW_INDEX": IDX, **(env or {})})
    for line in p.stdout:
        log("  " + line.rstrip())
    rc = p.wait()
    log(f"  → 退出码 {rc}")
    return rc


def approved_questions():
    ap = c.load_json(os.path.join(QDIR, "APPROVED"))
    if ap and os.path.isfile(ap.get("file", "")) and c.sha_file(ap["file"]) == ap.get("sha"):
        return ap["file"]
    return None


def latest_verified():
    """L1 用哪份题集：有有效的批准版就用批准版，否则用最近改动的草稿。"""
    approved = approved_questions()
    if approved:
        return approved
    cands = [os.path.join(QDIR, f) for f in os.listdir(QDIR) if f.endswith(".verified.json")] if os.path.isdir(QDIR) else []
    return max(cands, key=os.path.getmtime) if cands else None


def run_key(questions):
    """「这一版跑过没有」的指纹：题集文件 + 索引建成时间 + 原文层指纹（与 L1 的 key 同构）。"""
    m = c.load_json(os.path.join(IDX, "meta.json"), {})
    return f"{c.sha_file(questions)}|{m.get('built_at')}|{m.get('raw_fingerprint', {}).get('sha')}"


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--dry-run", action="store_true")
    ap.add_argument("--skip-index", action="store_true")
    ap.add_argument("--skip-l1", action="store_true")
    ap.add_argument("--skip-l2", action="store_true")
    ap.add_argument("--deadline-minutes", type=int, default=int(os.environ.get("EVAL_DEADLINE_MINUTES", 200)))
    ap.add_argument("--wait", action="store_true", help=argparse.SUPPRESS)
    a = ap.parse_args()
    log = Log()
    t_end = time.time() + a.deadline_minutes * 60
    left = lambda: int((t_end - time.time()) / 60)
    state = c.load_json(STATE, {})
    state.setdefault("runs", []).append({"at": c.now(), "dry_run": a.dry_run})
    log(f"夜间评测开始（预算 {a.deadline_minutes} 分钟）")
    rc_all, done = 0, []

    rc = stage(log, "preflight.py")
    pf = c.load_json(os.path.join(c.HOME, "preflight", "latest.json"), {})
    if rc != 0 or not pf.get("ok") or pf.get("at", "") < time.strftime("%Y-%m-%d"):
        log("预检未过，停止")
        state["runs"][-1]["result"] = "preflight-failed"
        c.save_json(STATE, state)
        return 1
    if a.dry_run:
        log("dry-run：预检通过，后续阶段不跑")
        return 0

    raw_now = c.raw_fingerprint()
    meta = c.load_json(os.path.join(IDX, "meta.json")) or {}   # 首跑没有 meta.json：不带默认值会得到 None
    if a.skip_index:
        log("跳过索引")
    elif meta.get("complete") and meta.get("raw_fingerprint", {}).get("sha") == raw_now["sha"]:
        log(f"索引已是最新（{meta['chunks']} 块，建于 {meta['built_at']}），跳过")
    else:
        if meta and not a.dry_run and meta.get("raw_fingerprint", {}).get("sha") != raw_now["sha"]:
            log("原文层指纹变了，重建索引")
            subprocess.run(["rm", "-rf", IDX], check=True)
        if left() < NEED_MIN["index"]:
            log(f"剩余 {left()} 分钟不够建索引，停")
            rc_all = 1
        elif stage(log, "build_raw_index.py") != 0:
            log("建索引失败，后续阶段停")
            rc_all = 1
        else:
            done.append("index")
    have_index = c.load_json(os.path.join(IDX, "meta.json"), {}).get("complete", False)

    q = latest_verified()
    if have_index and not rc_all and q and not a.skip_l1:
        meta = c.load_json(os.path.join(IDX, "meta.json"))
        key = f"{c.sha_file(q)}|{meta['built_at']}|{meta['raw_fingerprint']['sha']}"
        if state.get("l1", {}).get("key") == key and state["l1"].get("ok"):
            log(f"L1 已对当前题集与索引跑过（{state['l1'].get('out')}），跳过")
        elif left() < NEED_MIN["l1"]:
            log(f"剩余 {left()} 分钟不够跑 L1，停")
            rc_all = 1
        else:
            out = os.path.join(c.HOME, "runs", "l1-" + time.strftime("%Y%m%d-%H%M%S"))
            ok = stage(log, "l1_retrieval.py", [q, "--out", out]) == 0
            state["l1"] = {"key": key, "ok": ok, "out": out, "at": c.now()}
            c.save_json(STATE, state)
            if ok:
                done.append("l1")
            else:
                rc_all = 1
    elif not q:
        log("没有已核验的题集，L1 跳过")

    # L2 冒烟（1 题 × 2 臂 ≈ 6 次调用）：用草稿题集走通全链路，产物只作自检、不作结果——
    # 这样首次正式跑批（需批准）不会在无人值守时才暴露问题。EVAL_NIGHT_SMOKE_L2=0 关闭。
    if have_index and not rc_all and q and os.environ.get("EVAL_NIGHT_SMOKE_L2", "1") == "1" \
            and not state.get("l2_smoke", {}).get("ok") and os.path.isfile(os.path.join(HERE, "l2_pilot.py")):
        if left() < NEED_MIN["l1"]:
            log(f"剩余 {left()} 分钟不够跑 L2 冒烟，停")
            rc_all = 1
        else:
            out = os.path.join(c.HOME, "runs", "l2-smoke-" + time.strftime("%Y%m%d-%H%M%S"))
            ok = stage(log, "l2_pilot.py", [q, "--out", out, "--limit", "1"], env={"EVAL_MAX_LLM_CALLS": "12"}) == 0
            state["l2_smoke"] = {"ok": ok, "out": out, "at": c.now()}
            c.save_json(STATE, state)
            if ok:
                done.append("l2-smoke")
            else:
                rc_all = 1

    approved = approved_questions()
    if a.skip_l2:
        log("按要求跳过 L2")
    elif not approved:
        log("题集未批准（无有效 APPROVED 标记），L2 不跑")
    elif not os.path.isfile(os.path.join(HERE, "l2_pilot.py")):
        log("L2 脚本尚未就位，跳过")
    elif rc_all or not have_index:
        log("前面有阶段失败，L2 不跑")
    elif state.get("l2", {}).get("ok") and state["l2"].get("key") == run_key(approved):
        log(f"L2 试点已对当前题集与索引跑过（{state['l2'].get('out')}），跳过")
    elif left() < NEED_MIN["l2"]:
        log(f"剩余 {left()} 分钟不够跑 L2，停")
        rc_all = 1
    else:
        out = os.path.join(c.HOME, "runs", "l2-" + time.strftime("%Y%m%d-%H%M%S"))
        # 上一轮的目录交给 l2_pilot --reuse：题目没变的 (题, 臂) 搬记录，只为改动的题和新臂花钱
        prev = state.get("l2", {}).get("out")
        ok = stage(log, "l2_pilot.py", [approved, "--out", out] + (["--reuse", prev] if prev and os.path.isdir(prev) else [])) == 0
        state["l2"] = {"key": run_key(approved), "ok": ok, "out": out, "at": c.now(), "questions": approved}
        c.save_json(STATE, state)
        if ok:
            done.append("l2")
        else:
            rc_all = 1

    state["runs"][-1].update({"result": "ok" if not rc_all else "partial", "done": done})
    c.save_json(STATE, state)
    log(f"NIGHT RESULT: {'ok' if not rc_all else 'partial'}；完成阶段 {done or '无'}；剩 {left()} 分钟")
    return rc_all


def tail(path, n=45):
    lines = open(path, encoding="utf-8", errors="replace").read().splitlines() if os.path.isfile(path) else []
    return "\n".join(lines[-n:])


def launch(argv):
    """默认脱离调用方会话：批跑要 20–60 分钟，agent 的前台命令 10 分钟就会被超时杀掉。"""
    if "--wait" in argv:
        info = c.load_json(PID)
        if not info:
            print("没有后台批跑记录")
            return 1
        try:
            while True:                       # 进程还在就等；每 15 秒探一次
                os.kill(info["pid"], 0)
                time.sleep(15)
        except ProcessLookupError:
            pass
        print(tail(info["log"]))
        return 0
    if os.environ.get("EVAL_NIGHT_CHILD") == "1":
        return main()                         # 子进程：真正干活
    os.makedirs(LOG_DIR, exist_ok=True)
    log_path = os.path.join(LOG_DIR, "night-" + time.strftime("%Y%m%d-%H%M%S") + ".log")
    with open(log_path, "w", encoding="utf-8") as lf:
        child = subprocess.Popen([sys.executable, os.path.abspath(__file__), *argv],
                                 env={**os.environ, "EVAL_NIGHT_CHILD": "1"}, stdout=lf,
                                 stderr=subprocess.STDOUT, start_new_session=True)
    c.save_json(PID, {"pid": child.pid, "log": log_path, "at": c.now()})
    print(f"夜间评测已在后台启动（pid {child.pid}，日志 {log_path}）；本命令等它结束，等不到可另开 `--wait` 接回。", flush=True)
    rc = child.wait()
    print(tail(log_path))
    return rc


if __name__ == "__main__":
    sys.exit(launch(sys.argv[1:]))
