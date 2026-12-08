#!/usr/bin/env python3
"""夜间入口（幂等；23:53 槽位跑的就是它）：L0 预检 → R 线索引 → L1 检索层 → L2 试点（需批准）。

- 每一步先看产物：在且指纹一致就跳过，所以连跑几晚是安全的。
- L2 只在题集批准标记有效（~/kb-eval/questions/APPROVED 与批准版文件哈希一致）时才跑。
- LLM 调用总预算由 L2 脚本自己执行（EVAL_MAX_LLM_CALLS）；这里只管时间闸：默认 200 分钟内必须结束
  （23:53 起跑到 03:13 前，给 04:10 的 cron 留出一小时余量）。
- 对生产不发写语句：不写 kb-storage / dist，不重启任何服务，不跑 cargo / npm。钥匙口径见
  common.py 头注——wiki 令牌走专用评测账号（~/kb-eval/auth.json；本入口父进程登录一次、经
  stage() 下发复用，批尾 logout() 把那行 refresh_tokens 吊销）；LLM 与生产共用 ZAI_API_KEY
  和同一 5 小时额度窗。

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
    """子进程跑一个阶段脚本，输出同时进日志；返回退出码。env 为追加的环境变量。

    父进程已登录时把令牌下发复用（12-08 复审 N-5 后半：此前每个阶段子进程各登录一次，
    一晚落好几行 refresh_tokens；现在整批只落一行、批尾吊销）。外部注入的 WIKI_TOKEN 优先，不覆盖。"""
    cmd = [sys.executable, os.path.join(HERE, script), *args]
    log("$ " + " ".join(cmd[1:]))
    e = {**os.environ, "EVAL_RAW_INDEX": IDX, **(env or {})}
    tok = c.token_or_none()
    if tok and "WIKI_TOKEN" not in os.environ:
        e["WIKI_TOKEN"] = tok
    p = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, env=e)
    for line in p.stdout:
        log("  " + line.rstrip())
    rc = p.wait()
    log(f"  → 退出码 {rc}")
    return rc


def approved_questions():
    return c.approved_file()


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
    ap.add_argument("--wait", action="store_true", help=argparse.SUPPRESS)  # 兼容位：--wait 在 launch() 处理
    a = ap.parse_args()
    log = Log()
    try:
        c.token()          # 父进程登录一次，stage() 下发复用（12-08 复审 N-5 后半）
        return _night(a, log)
    finally:
        if c.logout():
            log("已收尾吊销本批的评测令牌（refresh_tokens 行置 revoked）")


def _night(a, log):
    # EVAL_INDEX_DIR 指错即整删目录（重建先 rm -rf）——索引产物只允许落 ~/kb-eval/index 之下
    # （12-08 评审 M-11：L2 run 目录的 meta.json 没有 raw_fingerprint 键，指错一次全没）。
    idx_root = os.path.realpath(os.path.join(c.HOME, "index"))
    idx_real = os.path.realpath(IDX)
    if idx_real != idx_root and not idx_real.startswith(idx_root + os.sep):
        log(f"EVAL_INDEX_DIR={IDX} 不在 {idx_root} 之下——拒绝启动（指纹变化会整删该目录）")
        return 1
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
        stale = bool(meta) and meta.get("raw_fingerprint", {}).get("sha") != raw_now["sha"]
        if left() < NEED_MIN["index"]:
            log(f"剩余 {left()} 分钟不够建索引，停")
            rc_all = 1
        else:
            # 先判时间、再删（12-08 评审 M-11：rm -rf 之后才看剩余时间，删完才停=白删）。
            if stale:
                log("原文层指纹变了，重建索引")
                subprocess.run(["rm", "-rf", IDX], check=True)
            if stage(log, "build_raw_index.py") != 0:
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

    # L2 冒烟（1 题 × 3 臂：名义 9 次、最坏 27 次——预算给 30；12-08 评审 M-19/M-20）：
    # 用批准版题集走通全链路，产物只作自检、不作结果——首次正式跑批（需批准）不在无人值守时
    # 才暴露问题。冒烟也走批准门（草稿题集同样花判分模型调用）；失败只记状态不阻断正式 L2
    # （正式跑自带完整预算与逐条错误面，次晚冒烟自愈）。EVAL_NIGHT_SMOKE_L2=0 关闭。
    approved_smoke = approved_questions()
    if have_index and not rc_all and os.environ.get("EVAL_NIGHT_SMOKE_L2", "1") == "1" \
            and not state.get("l2_smoke", {}).get("ok") and os.path.isfile(os.path.join(HERE, "l2_pilot.py")):
        if not approved_smoke:
            log("题集未批准，L2 冒烟不跑（冒烟同样走批准门）")
        elif left() < NEED_MIN["l1"]:
            log(f"剩余 {left()} 分钟不够跑 L2 冒烟，停")
            rc_all = 1
        else:
            out = os.path.join(c.HOME, "runs", "l2-smoke-" + time.strftime("%Y%m%d-%H%M%S"))
            ok = stage(log, "l2_pilot.py", [approved_smoke, "--out", out, "--limit", "1"],
                       env={"EVAL_MAX_LLM_CALLS": "30"}) == 0
            state["l2_smoke"] = {"ok": ok, "out": out, "at": c.now()}
            c.save_json(STATE, state)
            if ok:
                done.append("l2-smoke")
            else:
                log("L2 冒烟失败：不阻断正式 L2（正式跑自带完整预算与错误面；次晚冒烟自愈）")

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
        # 上一轮的目录交给 l2_pilot --reuse：题目没变的 (题, 臂) 搬记录，只为改动的题和新臂花钱。
        # 沿用前先比对上一轮 meta.json 的 KB 指纹 / 索引建成时间 / 模型配置——因索引或 KB 变了
        # 触发的复跑，对没改动的题搬旧记录 = 新报告抬头印新指纹、记录却是旧上下文的回放
        # （12-08 评审 M-15）；对不上就不带 --reuse，全部现跑。
        reuse = None
        prev = state.get("l2", {}).get("out")
        if prev and os.path.isdir(prev):
            pm = c.load_json(os.path.join(prev, "meta.json"), {})
            idx_meta = c.load_json(os.path.join(IDX, "meta.json"), {})
            why = []
            if pm.get("kb", {}).get("sha") != c.kb_fingerprint().get("sha"):
                why.append("KB 指纹变了")
            if pm.get("index_built_at") != idx_meta.get("built_at"):
                why.append("索引重建过")
            if (pm.get("answer_model"), pm.get("judge_model"), pm.get("thinking")) != (c.ANSWER_MODEL, c.JUDGE_MODEL, c.THINKING):
                why.append("模型/thinking 配置变了")
            if why:
                log("不沿用上一轮记录（" + "；".join(why) + "）：全部 (题, 臂) 现跑")
            else:
                reuse = prev
        # 墙钟截止传给 l2_pilot（12-08 评审 M-18：L2 只受调用预算约束，时间闸必须进到调用循环里）
        ok = stage(log, "l2_pilot.py", [approved, "--out", out]
                   + (["--reuse", reuse] if reuse else [])
                   + ["--deadline-at", str(int(t_end))]) == 0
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


def _night_is_running(pid):
    """pid 活着**且**命令行确实是 run_night.py 才算真批跑（12-08 复审 N-9：
    只判 pid 号会把复用该号的无关长命进程当成批跑，锁变粘性拒绝）。ps 不可用时保守地当作在跑。"""
    try:
        r = subprocess.run(["ps", "-p", str(pid), "-o", "command="], capture_output=True, text=True, timeout=5)
        out = r.stdout.strip()
    except Exception:  # noqa: BLE001 — 探测失败宁可误拒也不双跑
        return True
    return bool(out) and "run_night.py" in out


def launch(argv):
    """默认脱离调用方会话：批跑要 20–60 分钟，agent 的前台命令 10 分钟就会被超时杀掉。"""
    if "--wait" in argv:
        info = c.load_json(PID)
        if not info:
            print("没有后台批跑记录")
            return 1
        t0 = time.time()
        wait_cap = int(os.environ.get("EVAL_WAIT_MAX_MINUTES", 240)) * 60   # 无上限的等会挂死调用方（复审 N-9）
        try:
            while True:                       # 进程还在就等；每 15 秒探一次
                os.kill(info["pid"], 0)
                if time.time() - t0 > wait_cap:
                    print(f"等待超过 {wait_cap // 60} 分钟上限，放弃（日志仍在 {info.get('log', '?')}，可再 --wait）")
                    return 1
                time.sleep(15)
        except ProcessLookupError:
            pass
        print(tail(info["log"]))
        return 0
    if os.environ.get("EVAL_NIGHT_CHILD") == "1":
        return main()                         # 子进程：真正干活
    # 并发锁（12-08 评审 M-13）：night.pid.json 此前只写不读，手工跑与自动化撞车时两个进程
    # 会同时以 w+ 打开同一个 emb.npy。pid 活着且确实是本脚本才拒绝二跑（复审 N-9：核对命令行，
    # 防 PID 复用的粘性拒绝；PermissionError 同样按「在跑」处理）；残留直接覆盖。
    info = c.load_json(PID)
    if info and info.get("pid"):
        try:
            os.kill(info["pid"], 0)
            if _night_is_running(info["pid"]):
                print(f"已有后台批跑在执行（pid {info['pid']}，日志 {info.get('log', '?')}）；"
                      "并发跑会撞 calls.json 计数与索引目录——等它结束或核对 night.pid.json 后再启。", flush=True)
                return 2
            print(f"night.pid.json 里的 pid {info['pid']} 已被其他进程复用，视为残留覆盖。", flush=True)
        except ProcessLookupError:
            pass
        except PermissionError:
            print(f"pid {info['pid']} 属于其他用户且活着，按批跑在执行处理。", flush=True)
            return 2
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
