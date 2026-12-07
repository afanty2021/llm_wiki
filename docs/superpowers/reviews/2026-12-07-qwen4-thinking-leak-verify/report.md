# Qwen4 思考泄漏：修复会话（sess_222e9f76）独立核实报告

- **日期**：2026-12-07（20:14–20:40）
- **席别**：独立核实席（另一会话 sess_222e9f76 在 20:06 落地修复并汇报；本席逐项复核，不采信其自报）
- **结论**：根因订正成立、两层修复已正确上线且经变异/对照双验证；本席上午自报的根因（「模型自开 think、概率性触发」）**错误**，已订正。

## 一、事故与修复声明（被核实对象）

12-07 三次 Qwen4 思考泄漏投递给管理员：10:43:54（2207 字，session 20261206_214950_3b9c72dd msg 22885）、11:46:41（954 字）、11:50:38（5678 字，session 20261207_111102_ca551912 msg 22932/22934）。修复会话的声明：

1. 根因订正：生产上思考**从未关过**——Hermes 回落时把全局 `agent.reasoning_effort: high` 以**顶层 `reasoning_effort: "high"`** 发出（custom profile），omlx qwen4_moe 见字符串 effort 即 `pop("enable_thinking")`；泄漏出口 = omlx `ThinkingParser.finish()` 恢复分支把未闭合思考原样发进 content。
2. 决定性修复：主配置 `agent.reasoning_overrides: {Qwen4-35B-A3B-4bit: none}`。
3. 兜底守卫：Hermes `a766fe63a8`（`agent/turn_response_intake.py::_repeats_reasoning`），content 与 reasoning 逐字相等即清空 content、走既有空响应阶梯。

## 二、逐项核实结果（全部通过）

| 项 | 本席独立手段 | 结果 |
|---|---|---|
| 根因·Hermes 侧 | 读 `plugins/model-providers/custom/__init__.py:71-84`（检出与 live workspace 逐字节相同）：`{'enabled':True,'effort':'high'}` → 无条件发顶层 `reasoning_effort:"high"` | ✅ |
| 根因·omlx 侧 | 读 `omlx/engine/vlm.py:379-396`：qwen4_moe 遇字符串 effort → `pop("enable_thinking")`；该逻辑随上游 `8b153658`（PR #5953，12-05）入本地，8001 进程 12-06 08:44 起在跑 | ✅ |
| 根因·线上复现 | 8001 直发三组合（小请求） | 仅 `enable_thinking=false`→0 思考；+`effort=high`→863 字思考；+`effort=none`→0（evidence/live-combo-repro.txt） |
| 三组回放数字 | 不看会话自报，独立重算 `/private/tmp/omlx-leak-replay/out/*.jsonl` 结构字段 | 基线 0/18 重开；冲突组 15/15 全开 + 1 例精确 duplicate；修复组 0/7（evidence/replay-tally.txt） |
| 决定性修复 | 网关 venv + live workspace 代码实跑 `resolve_reasoning_config` + custom profile wire 组装 | 回落 Qwen4 → `{'enabled': False}` → wire `reasoning_effort:"none"`；主模型 glm 仍 high；override 键与回落条目模型名精确一致 |
| profile 覆盖面 | 经 Hermes loader 读 lt-tutor / zops | 两 profile `agent.reasoning_effort` 本就是 `none`，无需改 |
| 守卫·比较时序 | 查剥闭合标签位置：`_assistant_content_for_storage`（chat_completion_helpers.py:1647）在 intake 之后；冲突组 duplicate 样本 wire 层 content==reasoning==583 且双方都带 `</function></tool_call>` | 守卫在剥标签之前比较，打不空 |
| 守卫·不被绕回 | `answer_in_reasoning` 主/lt-tutor 配置均未启用；三 profile `streaming.enabled=false`（整轮结束才投递） | 拦在投递前，不会被「提升为答案」翻回 |
| 守卫·恢复终态 | 读 `agent/turn_empty_response.py` | 思考接回续写 → 重试 → 回落 → 终态 `(empty)`，reasoning 不进投递文本 |
| 测试 | 官方 runner 重跑 + 临时拷贝删守卫调用点变异 | 3 passed；变异后 2 红 1 绿，红在「独白成为 final_response」（evidence/guard-mutation.txt） |
| 部署 | 进程/日志/文件三面 | 20:05:55 kickstart 重启时 active=0、cron=0（非周报窗）；20:06:01 三平台全连；重启后零 ERROR/零插件失败；memory 插件两条链接在且可解析；workspace `agent/` 与 HEAD 逐文件相同（diff -rq 净） |
| 提交/推送 | `git rev-parse origin/lt-tutor-vendor-patches` | = `a766fe63a8`，已推 |

## 三、对上午诊断的订正（本席自纠）

上午核实席（同一会话）的「每环生效、模型自开 think、概率性触发」结论错误：`extra_body resolved` 行只是请求组装侧信号，决定行为的是相邻的 `reasoning_config resolved` 行；上午的「36K 忠实回放干净」实为未复刻生产参数（漏发顶层 effort）的反证，被误读为概率性。泄漏是**确定性**的；「干净/泄漏」分裂只取决于思考流是否在闭合前 EOS。已同步订正项目记忆（主题文件 + MEMORY.md 索引 + fix-completeness-traps #62）。

## 四、遗留与验证点

1. **真实回落尚未行使修复**：1308 窗 15:00:45 重置后无回落。下次回落 `agent.log` 应出 `Fallback Qwen4-35B-A3B-4bit: reasoning_config resolved: {'enabled': False}`（真签名；`extra_body resolved` 行证明不了关思考）。
2. **行为变化窗口**：12-06 08:44 ~ 12-07 20:06 间所有 Qwen4 回落回合（含此前当「健康对照」记的产出）实际是 thinking=high 跑的；此后回落产出质量（选书比对、04:10 cron 简报回落）需重新观察。
3. `73013aa7fe`（facade 修复，此前标「本地未推待裁」）被连带推上 origin——若该裁定未做，需补认。
4. 守卫只覆盖「逐字相等」形态，是兜底非主修；决定性修复只存在于 live 配置，换回落模型名或动 `reasoning_overrides` 会静默带回冲突。可选硬化：Hermes 代码层对 `enable_thinking:false` 与分级 effort 同发自相矛盾时调和（待所有者裁定）。
5. 上游 omlx 侧冲突处理出处（会话称 #6038）未核到；本地确认的引入点是 `8b153658`。
6. 会话转述的「Hermes 存储层 `strip_stray_closers`」函数名不存在，实为 `strip_think_blocks`（`_STRAY_TOOL_CALL_CLOSER_PATTERN`）——结论不受影响，特此订正。

## 五、证据文件

- `evidence/live-combo-repro.txt`：8001 三组合线上复现（仅结构计数）
- `evidence/replay-tally.txt`：三组回放的独立重算（分类计数 / 重开率 / 近重复样本的 wire 层相等性）
- `evidence/guard-mutation.txt`：守卫测试绿跑 + 变异红跑摘要

回放材料：state.db（只读）+ `/private/tmp/omlx-leak-replay/` 脚本（易失）；重建方法要点已写入项目记忆（`system_prompts` 表按 hash 钉系统提示与完整 tools 数组，缺 tools 忠实度仅 ~70%；与日志 prompt_tokens 差恒定 ≈586 = 封面图视觉 token）。
