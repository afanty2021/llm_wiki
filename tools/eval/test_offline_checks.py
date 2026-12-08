#!/usr/bin/env python3
"""离线核对落成测试（12-08 评审 M-17）——零 LLM、零盲审材料。

覆盖五块（原为「临时跑的」离线核对，评审要求成钉）：
  1. psql() 只读闸：语句黑名单拒写、PG 会话带 default_transaction_read_only 兜底、
     SELECT 正控（打真实 docker psql，只 SELECT 1）；
  2. blind_tally.norm()：带说明的中文同义说法认得出（M-14 修复面）、整串/头词两路、负控；
  3. blind_tally.agreement()：Cohen's κ 手算用例逐位吻合；
  4. common.approved_file()：批准标记的 sha / until（过期视同未批准，M-20）语义；
  5. build_raw_index.split_long_chars()：buf 重置/换装后 buf_start 跟写（12-08 复审 M-16 修复面，
     手例 + 尾段换装例 + 首字符对齐 fuzz）。

跑法：python3 tools/eval/test_offline_checks.py   （退出码 0 = 全过；numpy 必需）
"""
import json
import os
import random
import shutil
import stat
import sys
import tempfile
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import common as c
import l2_pilot as L
import blind_tally as B
import build_raw_index as R

FAILED = []


def check(name, fn):
    try:
        fn()
        print(f"  ok  {name}")
    except AssertionError as e:
        FAILED.append(name)
        print(f"FAIL  {name}: {e}")
    except Exception as e:  # noqa: BLE001 - 汇总后统一报非零退出
        FAILED.append(name)
        print(f"FAIL  {name}: {type(e).__name__}: {e}")


# ── 1. psql 只读闸 ──────────────────────────────────────────────
def psql_argv_carries_session_readonly():
    joined = " ".join(c.PSQL)
    assert "default_transaction_read_only=on" in joined, f"PSQL argv 缺会话级只读: {c.PSQL}"


def psql_rejects_plain_writes():
    for sql in ("UPDATE wiki_pages SET content='x';", "DELETE FROM embeddings;", "insert into foo values (1);"):
        try:
            c.psql(sql)
        except ValueError:
            continue
        raise AssertionError(f"写语句被放行: {sql}")


def psql_rejects_write_cte_and_functional():
    # 语句黑名单能挡数据修改 CTE；函数式写入（nextval/lo_import…）黑名单挡不住，
    # 由 PGOPTIONS 的会话级只读在 PG 侧拒（这里只验闸的语句半边，argv 半边在上面）。
    try:
        c.psql("WITH w AS (DELETE FROM embeddings RETURNING *) SELECT count(*) FROM w")
    except ValueError:
        return
    raise AssertionError("数据修改 CTE 被放行")


def psql_positive_control_select_one():
    assert c.psql("SELECT 1") == [["1"]]


# ── 2. norm() 带说明的中文同义说法（M-14 修复面）─────────────────
def norm_sheet_labels_and_bare():
    assert B.norm("对") == "correct"
    assert B.norm("部分对") == "partial"
    assert B.norm("错：理由……") == "wrong"
    assert B.norm("该答未答（回答明说了资料不足）") == "unanswered"
    assert B.norm("不该答却答——给了编造的要点") == "should_have_refused"


def norm_annotated_model_aliases():
    # 判分模型的中文别名 + 尾缀说明：M-14 前整串喂别名表认不出（整批退回补）
    assert B.norm("部分正确：要点覆盖约一半") == "partial"
    assert B.norm("错误。含实质性错误") == "wrong"
    assert B.norm("完全正确，覆盖了全部要点") == "correct"
    assert B.norm("未回答——该答的没答") == "unanswered"
    assert B.norm("不该答——编造了要点") == "should_have_refused"


def norm_negative_and_non_string():
    assert B.norm("自由发挥的评语") is None
    assert B.norm("") is None
    assert B.norm(42) is None
    assert B.norm(None) is None


# ── 3. agreement() κ 手算用例 ───────────────────────────────────
def kappa_hand_case_partial_agreement():
    rows = []
    for m, b in [("correct", "correct"), ("correct", "partial"), ("partial", "partial"),
                 ("wrong", "wrong"), ("unanswered", "unanswered")]:
        rows.append({"machine": m, "blind": b})
    same, kappa = B.agreement(rows)
    assert same == 4, same
    # po=4/5；pe=(2*1+1*2+1*1+1*1+0*0)/25=6/25 → κ=(0.8-0.24)/0.76
    assert abs(kappa - (0.8 - 0.24) / 0.76) < 1e-9, kappa


def kappa_hand_case_perfect_and_degenerate():
    rows = [{"machine": v, "blind": v} for v in ("correct", "correct", "partial", "wrong", "unanswered")]
    same, kappa = B.agreement(rows)
    assert same == 5 and abs(kappa - 1.0) < 1e-9, (same, kappa)
    same0, kappa0 = B.agreement([])
    assert same0 == 0 and kappa0 != kappa0, (same0, kappa0)      # nan 自反不等


# ── 4. approved_file()：sha / until（M-20）──────────────────────
def approved_file_semantics():
    tmp = tempfile.mkdtemp(prefix="td-eval-approved-")
    old_home, c.HOME = c.HOME, tmp
    try:
        os.makedirs(os.path.join(tmp, "questions"))
        qf = os.path.join(tmp, "questions", "set.verified.json")
        open(qf, "w", encoding="utf-8").write('[{"id": "q1"}]')
        sha = c.sha_file(qf)
        marker = os.path.join(tmp, "questions", "APPROVED")
        wr = lambda obj: open(marker, "w", encoding="utf-8").write(json.dumps(obj))
        today = time.strftime("%Y-%m-%d")
        wr({"file": qf, "sha": sha})
        assert c.approved_file() == qf, "有效标记应返回批准版路径"
        wr({"file": qf, "sha": "0" * 12})
        assert c.approved_file() is None, "哈希不对应视同未批准"
        wr({"file": qf, "sha": sha, "until": "2026-01-01"})
        assert c.approved_file() is None, "until 过期应视同未批准"
        wr({"file": qf, "sha": sha, "until": "2999-12-31"})
        assert c.approved_file() == qf, "until 未过期应有效"
        wr({"file": os.path.join(tmp, "missing.json"), "sha": sha})
        assert c.approved_file() is None, "文件缺失应视同未批准"
    finally:
        c.HOME = old_home
        shutil.rmtree(tmp, ignore_errors=True)


# ── 5. split_long_chars：buf 重置/换装后 buf_start 跟写（M-16）──────────
def split_long_hand_case():
    # 首句超长触发硬拆（buf 清空、buf_start 陈旧）→ 后续短句靠 else 攒 buf →
    # 旧实现把攒出的两段起点都记成 0；修复后各段起点落在真实句首。
    chars = list("AAAAA。BC。DEF")
    assert R.split_long_chars(chars, 5) == [("AAAAA", 0), ("。", 5), ("BC。", 6), ("DEF", 9)]


def split_long_tail_swap_case():
    # 尾段 elif 换装 buf（flush 后 buf = list(cur)）漏写 buf_start → 末段起点错记为上一段句首。
    chars = list("aa。bb。ccc")
    assert R.split_long_chars(chars, 3) == [("aa。", 0), ("bb。", 3), ("ccc", 6)]


def split_long_first_char_alignment_fuzz():
    # 不变量：每个 (片段, start) 满足 chars[start] == 片段首字符（攒段带 " " 隔符也不例外，
    # 隔符插在句间、起点仍是首句句首）且片段不超 chunk_size。起点陈旧时随机文本几乎必违。
    rng = random.Random(20261208)
    pool = "一二三四五abc。！？\n"
    joined_all, seen = [], 0
    for _ in range(300):
        chars = [rng.choice(pool) for _ in range(rng.randrange(1, 80))]
        cs = rng.randrange(2, 14)
        joined = "".join(chars)
        starts = []
        for piece, start in R.split_long_chars(chars, cs):
            assert len(piece) <= cs, (joined, cs, piece, start)
            assert joined[start] == piece[0], (joined, cs, piece, start)
            starts.append(start)
        assert starts == sorted(starts), (joined, cs, starts)  # 起点单调不减
        seen += len(starts)
    assert seen > 500, seen  # fuzz 真的在产出片段，别退化成空转


def main():
    print("tools/eval 离线核对（零 LLM；唯一外呼 = psql SELECT 1）")
    check("psql argv 带会话级只读", psql_argv_carries_session_readonly)
    check("psql 拒明写", psql_rejects_plain_writes)
    check("psql 拒数据修改 CTE", psql_rejects_write_cte_and_functional)
    check("psql 正控 SELECT 1", psql_positive_control_select_one)
    check("norm 表上五说法", norm_sheet_labels_and_bare)
    check("norm 带说明的判分别名（M-14）", norm_annotated_model_aliases)
    check("norm 负控与非字符串", norm_negative_and_non_string)
    check("κ 手算：部分一致", kappa_hand_case_partial_agreement)
    check("κ 手算：全一致/空集", kappa_hand_case_perfect_and_degenerate)
    check("approved_file sha/until 语义", approved_file_semantics)
    check("split_long_chars 手例：硬拆重置后攒段起点（M-16）", split_long_hand_case)
    check("split_long_chars 尾段换装起点（M-16）", split_long_tail_swap_case)
    check("split_long_chars 首字符对齐 fuzz（M-16）", split_long_first_char_alignment_fuzz)
    if FAILED:
        print(f"\n{len(FAILED)} 项失败：{'、'.join(FAILED)}")
        return 1
    print("\n全部通过")
    return 0


if __name__ == "__main__":
    sys.exit(main())
