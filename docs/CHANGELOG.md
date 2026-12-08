← [CLAUDE.md](../CLAUDE.md)

## 📋变更记录 (Changelog)

### 2026-12-08（深夜） - 复审收口批：N-4…N-10 / Info 6/8/9/11/13/18 + M-2/M-3/M-9/M-10/M-21 终态（所有者口令「其他问题都修掉」+ D-A…D-F）
- ✅ **harness 再修批（`tools/eval/`，本笔）**：**N-5** 「不写 PG」三处措辞改实话（common.py 头注 / run_night.py 头注 / CLAUDE.md 约束 10）+ **收尾吊销落地**——夜间入口父进程登录一次、令牌经 `stage()` 下发复用（每晚一行 `refresh_tokens`），批尾 `logout()` 置 revoked（外部注入 `WIKI_TOKEN` 不动；`/auth/logout` 对不存在 token 幂等 200 已实测）；**N-4** 「一律拒」按只读探针实测订正（set_config、pg_read_file、txid_current 在只读会话仍放行、库账号超级用户——防手滑非边界）+ 新钉「只读会话拒 DDL」（绕语句闸直打 PSQL argv）；**N-6** 「三晚」归因改「两天内交互与自动化合计（夜间自动化其实只有两笔）」；**N-9** pid 锁核对命令行身份（PID 复用不再粘性拒绝、`PermissionError` 显式处理）+ `--wait` 上限（`EVAL_WAIT_MAX_MINUTES` 缺省 240）；**Info 6** `until` 写法不合法视同未批准（fail-closed）；**Info 8** preflight 批准判定改走 `c.approved_file()`；**Info 9** 盲审表头写死评分格式（评分词放最前 + 分隔符集）；**Info 11** 「EVAL_* 注入」不实句订正；**M-21** show_passage docstring 绝对路径改 `~/` 形式。离线核对 13→**16 例**全绿（新增 logout 语义含幂等活探针、pid 身份核对、DDL 会话半边、until 非法写法），`run_night --dry-run` 全链路通（登录→下发→预检→吊销一行）。
- ✅ **M-10（src-server）**：`routes/search.rs` 抽 `fn rerank_requested(Option<bool>) -> bool`，provider 门与查询日志 `rerank_requested` 字段同源，3 条单测（`cargo test --lib` 7 passed；12-07 评审变异 LW-M4 型翻转的杀手=缺省用例）；`query_log::record` 接线抽 trait 记档（无 PG 单测不可达）。**M-9 记档**（TDBAM）：向量路下推须 vec0 身份元数据列迁移，顺延。
- 📄 **文档/技能**：**N-10** `references/author-bio-trim.md` 门 3 写明本地终端 + `WIKI_TOKEN` 令牌来源 + importlib 调用写法、补失败恢复路径（源件先还原）与向量面验收；已 `diff -rq` 后 cp 部署 live（唯一部署面=全局技能目录）。CHANGELOG 订正六处小账（M-12 句、三晚归因、until 句、分节标签、κ 括号、c7736a7f 上线口径）；`docs/superpowers/reviews/` 进 `.git/info/exclude`（Info 18，本地）。SKILL.md:61 本体与三道门语义未动，只补可执行性与恢复面。
- 🌙 **D-F**：今晚（12-08）23:53 夜间批**暂停**（跑批 automation 已删，剩余调度恰只有今晚一次；三晚额度已用两晚）。恢复 = 重建同款 automation（prompt 原文存评审目录 `material/`）。上批的 `--reuse` 指纹比对、批准门、pid 锁全数保留，恢复后行为不变。
- 🔧 同批（另两仓）：Hermes（N-7 告警钉补 `turn_author`、M-2 用例改名 `test_last_hop_*`、M-3 docstring 05:06→05:00、Info 3 运维页补读侧 `on_turn_start` 一跳）；TDBAM（N-3 动机三处按实测订正、N-8 else 分支两例、Info 2 画像帽刚过线钉、Info 12 运维页补 scene-condense 例外与最坏墙钟）。

### 2026-12-08（晚） - 复审 D-D 口令：实修 M-16（build_raw_index.split_long_chars 起点记账）
- ✅ **M-16 实修**：`tools/eval/build_raw_index.py::split_long_chars` 两处缓冲区重置/换装后 `buf_start` 未跟写——循环内硬拆把 `buf` 清空后，后续短句经 else 分支攒段时沿用陈旧起点；尾段 elif 换装 `buf` 漏写起点，末尾 flush 记错段首。修复 = buf 空转非空时统一写 `buf_start = cur_start`、尾段换装与循环 elif 同式成对写。**片段文本零变化**（400 例随机差分：文本新旧全等、227 例起点改判正确），只影响 chunks.jsonl 的 `start` / `heading` 诊断字段；与 Rust `chunk_for_embedding` 的文本逐字一致不受影响。成钉 3 例进 `test_offline_checks.py`（手例 / 尾段换装例 / 首字符对齐 fuzz，离线核对 10→13 例），变异验证 MUT-A/B/C 各回退一处修复面皆红、恢复全绿（账本 `docs/superpowers/reviews/2026-12-08-fixes-rereview-max/evidence/m16-fix-mutation.txt`）。**账目订正**：上节 P1 批（`3b570ac6`）标题与条目写「M-11…M-20」当时**不含 M-16**（12-08 复审 N-1 指出、所有者 D-D 口令实修），自本笔起 M-16 落真。

### 2026-12-08（傍晚 18:56） - P1 收口批：eval harness 小修批（M-11…M-20）+ 离线核对成钉（M-17）+ 文档补账（M-22/23/25/26）
- ✅ **harness 小修批**（12-07 评审 Minor，`tools/eval/`，本笔）：**M-11** `EVAL_INDEX_DIR` 启动即断言在 `~/kb-eval/index` 之下（指错即整删产物的触发面封死）+ 索引重建先判剩余时间后 `rm -rf`（原来是先删后判，白删）；**M-12** `psql()` 的 docker exec 加 `-e PGOPTIONS=-c default_transaction_read_only=on` 会话级只读兜底——兜底只拒 DDL / 大对象导入这一类（12-08 复审只读探针实测：set_config、pg_read_file、txid_current 在只读会话仍放行，库账号是超级用户；这道闸防手滑、不是安全边界）；**M-13** 夜间入口启动读 `night.pid.json`（此前只写不读），pid 活着拒绝二跑（并发跑会以 w+ 同撞 emb.npy）；**M-14** `blind_tally.norm()` 兜底改 `norm_verdict(头词)` + 头词切分补句读/破折号——带说明的中文判分别名（「部分正确：要点覆盖约一半」等）此前整串喂别名表认不出、整批回收被退回；**M-15** 正式 L2 沿用上一轮 `--reuse` 前比对旧 run meta.json 的 KB 指纹 / 索引建成时间 / 模型与 thinking，对不上不带 `--reuse` 全部现跑（防「新抬头印新指纹、记录是旧上下文回放」）；**M-18** 墙钟截止 `--deadline-at` 传入 `l2_pilot`，每 (题, 臂) 开跑前查（原时间闸只在阶段之间，L2 内部只受调用预算约束）；**M-19** 冒烟预算 12→30（三臂名义 9 / 最坏 27，注释同步改三臂）、冒烟失败只记状态不阻断正式 L2（正式跑自带完整预算与逐条错误面，次晚自愈）；**M-20** 批准门扩围：L2 冒烟也走批准门（草稿题集同样花判分调用）、`l2_pilot` 手工直调缺有效批准标记即拒（`--allow-unapproved` 显式豁免）、`APPROVED` 标记支持可选 `until` 截止日期（过期视同未批准；当晚所有者已设 `until = 2026-12-31`，12-08 复审补「写法不合法亦视同未批准」）。
- ✅ **M-17**：离线核对落成 `tools/eval/test_offline_checks.py`（零 LLM；唯一外呼 = psql `SELECT 1`）——psql 只读闸三例 + 正控、norm 表上五说法 / 带说明判分别名 / 负控、Cohen's κ 手算用例（部分一致 4/5 · κ=(0.8−0.24)/0.76、全一致 κ=1、空集 nan）、`approved_file()` 的 sha/until 语义；`python3 tools/eval/test_offline_checks.py` 一键复跑，10/10 过。
- 📄 **M-22 补账**：12-06/07 五笔提交的 CHANGELOG 条目见下节；12-08 上午两笔（`d46a3199` / `fd8068ff`）与本笔一并记账。
- 📄 **M-23**：CLAUDE.md 四处缺口补齐（服务端条补 `search_query_logs` 入口；约束 2 补带新迁移的手工部署顺序与集成测试 `--ignored` 用例会写 live PG 一行的知情；约束 6 补「进公开仓一律合成标识」；新增约束 11 Qwen4 思考泄漏修复的「恢复主配置后必须复查」条款）；头部 Last Updated → 12-08。
- 📄 **M-25/M-26（跨仓）**：Hermes fork `docs/ops-cron-memory-knobs.md`、TDBAM `docs/ops-capture-policy-and-timeouts.md` 各一页运维文档（cron 三件套 / 捕获策略 fail-open / 预取塑形常数 / llm.timeoutMs 管 L1+L2+L3），并写入「回归钉与变异验证的变异清单随提交或评审目录归档（可复跑）」惯例（M-26）。
- 🌙 **今晚 23:53 夜间批不受损**：`--dry-run` 预检通过（批准标记有效）；各阶段幂等跳过逻辑未动；pid 锁对已退进程直接放行。

### 2026-12-08（傍晚 18:32） - 评审处置批：D2 评测凭证专用账号 + D6 样板裁剪三道门（12-07 评审 I-2 / M-24）
- ✅ **D2（`d46a3199`，I-2）**：`tools/eval/common.py::token()` 缺 `WIKI_TOKEN` 改走 `~/kb-eval/auth.json`（专用评测账号 **svc-eval**，0600）登录，缺凭证**硬停**——退役静默回落 `wiki-cleanup.py::login_default()`（共享工具账号 svc-transcriber，两天内交互与自动化运行合计积 36 行未吊销 `refresh_tokens`，夜间自动化其实只有两笔；12-08 已清账并备份 ~/kb-dumps/eval-auth-20261208/）；common.py 头注与 run_night.py 口径改实话（评测登录会落令牌行、LLM 与生产共用 ZAI_API_KEY 同一 5 小时额度窗）；CLAUDE.md 新增硬约束 10。svc-eval 建号（users + team 916 member，bcrypt 同格式）与登录链 200 已实证。
- ✅ **D6（`fd8068ff`，M-24/D6）**：SKILL.md 第 61 行「郑新民简介样板段剪藏后裁剪」从常设指令降为指针，细则与**三道门**（所有者在场 / 裁前核对确为样板 / 经 API 改正文以触发重嵌——`put_page` 乐观锁写截断全文，src-server `update_page` 对新正文自动重嵌）迁 `references/author-bio-trim.md`；退役 12-05 首例的裸 SQL 直改 wiki_pages/embeddings 路径（会留陈旧向量）。已双份 cp 部署 live 并 `diff -rq` 验证。
- 🔧 同批（另一仓）：Hermes `573e3a7fdd`（I-1 端到端 4 例 + scheduler 探测丢弃 WARN + I-3 夹具换合成名）、TDBAM `687a6c5`（D5 L1 继承 llm.timeoutMs + I-3 夹具换合成名）——两 fork 的 CHANGELOG/文档在各自仓内。

### 2026-12-07 - 评测 harness / 查询日志 / 盲审回收 / 技能与核实报告五笔（补账，12-08 评审 M-22）
- ✅ **`a62c8c68` 检索查询日志 `search_query_logs`（迁移 022）**：`/api/v1/search` 路由层 best-effort 异步落一行——query / 调用方标签（`X-Wiki-Client` 头）/ 命中数 / 前几条结果 / 延迟；评测流量据此以 `X-Wiki-Client: eval` 排除。**上线**：二进制 12-06 23:19 起 live（提交 12-07 09:54 补——部署先于提交约 10.6 小时，期间 harness 对未提交代码跑过；表内 170 行与访问日志 170 请求双向零缺口）。**已知边界**：只记成功请求、延迟不含 provider 解析、无保留/清理策略、每请求一个写入无背压（评审 Info 4）。
- ✅ **`4637d899` 「检索原文 vs 查 wiki」双管线评测 harness（tools/eval，Python）**：同一批题走 R 原文索引 / W 等预算页头 / WF 整页三臂作答，裁判模型判准确度、引用核验回原文、算单次成本；夜间入口 `run_night.py`（23:53 槽位、幂等、L2 需批准）。**上线**：12-07 00:15 经夜间入口跑完正式 L2（51 分钟）、07:13 带 `--reuse` 复跑。**已知边界**：提交信息与两处文档串写的「全程只读、不写 PG」在缺省令牌路径不实且与生产共用 LLM 钥/额度窗未披露（评审 I-2，12-08 已处置）；其余 Minor 见评审报告（M-11…M-20：M-16 于 12-08 晚 D-D 批落真 `f2f87e61`，其余 12-08 P1 批全修）。
- ✅ **`c7736a7f` 盲审回收工具 `blind_tally.py` + 盲审表补「评分规则」列**：回收校验 / 对回 blind_key / 与机器判分的一致率（κ）/ 填表；盲审员所见字段与判分模型对齐。**上线**：12-07 10:35 提交，其后在真实回收上跑通（首轮回收暴露 M-14——带说明的判分别名整批退回，12-08 P1 批修复）。**已知边界**：`norm()` 的该面已于 M-14 修复并成钉。
- ✅ **`05b178d9` SKILL 第 61 行「作者固定样板段剪藏后裁剪」**：郑新民教授文末固定简介段（自「一一一一」分隔符起）属 boilerplate，剪藏后裁剪的规则回仓（live 12-05 起先行）。**已知边界**：评审 M-24 指出常设指令固化直写生产库且无裁前核对（12-08 D6 迁 `references/author-bio-trim.md` 三道门收口，`fd8068ff`）。
- ✅ **`386a61e4` Qwen4 思考泄漏修复独立核实报告**：根因订正确认（Hermes 回落同发顶层 `reasoning_effort:high`，omlx qwen4_moe 见字符串 effort 即丢 `enable_thinking`，思考从未关过；泄漏出口 = omlx `ThinkingParser.finish()` 恢复分支）；两层修复（主配置 `agent.reasoning_overrides{Qwen4: none}` + 守卫 `a766fe63a8`）全绿，回放三组数字独立重算吻合。**已知边界**：验证点 = 下次真实回落出 `reasoning_config resolved: {'enabled': False}`（尚未经真实回落行使）；决定性修复在 live 主配置里不入仓，恢复主配置后必须复查（CLAUDE.md 约束 11）。

### 2026-12-05（下午·续） - 复查席挂账清账批：Minor-10/11 + 探针预算传递一跳披露钉
- ✅ **Minor-10**：`teacher_tutor_web_clip` 关闭态 description 去掉「可以把正文复制发我」尾句（与 M-A1 关闭态文案相抵——lt-tutor 形态 schema 无 title/body，粘贴指引是引向收不了的通道）→ 改「如实告知提不了正文 + 请换一篇公开可读链接 + 本工具不收粘贴正文」；关闭态 description 新钉两断言（禁「复制发我」、须含「换一篇公开可读」）。
- ✅ **Minor-11**：`clip-pollution-rollback.md` 门 1 补「所有者本人」可操作判据（二选一）：企微会话 = 发起者 `wecom_userid` 是所有者的**管理员账户 `HuangZhengBo`**（走主 profile）；本地终端会话 = 所有者第一人称明确下令（cron/oneshot 自动回合不算「所有者在场」）。**教师号一律不算，含 `ggtms`**（所有者自测教师侧体验的教师号，走 lt-tutor profile——初版误把 ggtms 当授权身份，同日所有者纠错订正）。
- ✅ **披露钉**：`manualProbeHtml` 加 guards 注入接缝（第二参缺省 `fetchWithGuards`，生产行为零变化）+ 调用形状钉——「探针预算确实经 `manualProbeOptions()` 传入 fetchWithGuards」这一跳由披露转实测：变异 G4a（删选项参数）/G4b（预算改 60s）全 KILLED 且仅新钉红（账本应杀 24→26 全杀，`mutate_full.py` 归档补定义）。
- 422→**423 用例**；已部署：dist `3118cfdb…`→`2887df96…`（34 件）+ **网关重启**（kickstart -k，pid 65127→19612；description 变更须刷新进程内注册，杀子进程不够）；schema cache 双 profile 实证——主 profile=开启态形状不变（粘贴指引按设计保留）、lt-tutor 条目重启后刷新（「复制发我」消失、「换一篇公开可读」在）；技能 `clip-pollution-rollback.md` diff -rq 仓源↔live 零差异（references 现读盘即生效）。挂账三项（§9.7）当日全清。

### 2026-12-05（下午） - 收口批 max 复查席 With-fixes 最小补丁批（C0/I1/M11）
- 🔍 **max 复查席**（GLM-5.4$max Read-only 席，报告=reviews/2026-12-05-todays-changes-max/ 复查报告）：收口批对标问题全部真修、无同级新缺陷；1 Important（IMP-1 变异账本不可复核）+ 11 Minor。
- ✅ **IMP-1**：变异账本重生成（`evidence/fix-mutation-ledger.txt`，每枚附变异定义+杀手用例+实测；旧口径留档 `-run3.txt`）；F1b–F20 全量重跑 19 杀 + F2 等价存活（披露）；原评审 M9/M14 按名重跑**转 KILLED**（§七 P0-a 要求闭环）；新增 G1（M-4 文案前缀）/G2（I-1 既有 manual 允许覆盖）/G3（probeHtml 装配注入）三枚全杀；§9.1 的 M-3/M-4/M-5a 证据挂错订正。
- ✅ **Minor-1/2/3**：覆盖阻断路径回执不再带 `clipMode`/`bodyChars`（`CommitResult.blocked`，与落库 frontmatter 同源契约）；自动通道就地更新既有 manual 页的**非对称语义定案为 declare+钉**（真实抓取为准，重写后 md 不带手工标记——新钉一枚）；手工 io 装配抽 `defaultManualClipIo`/`manualProbeHtml`/`manualProbeOptions` 可导出工厂 + 装配钉（原删 `probeHtml` 注入行套件仍绿的盲区闭合）。
- 📄 **Minor-4/5/8/9**：约束 4 依据订正（`llm-wiki-training` 条目 `ttl_ms: 0`，陈旧面=网关进程内注册而非磁盘缓存）；约束 9 三查①从「非空」收紧为「须解析到用户插件目录路径」；M-13 的 #37 记档落 report §9.7；real-llm 注释「思考块已禁用」改显式未取证（--jinja 提示恢复）；web-clip.ts 三处残留注释清污（I-3 后「降级」口径、步骤 4 覆盖阻断、手工通道 docstring「跳过常驻链」改「探针只判可提取性」）。
- 🗂 **Minor-6/7**：`memory-plugin-userdir-smoke.txt` 补注 B 段「gateway cmd configured: False」量的是懒建 supervisor 未初始化、非发现失败；`deploy-verification.txt` 补 post 文件数 34 与提交树等价口径；冒烟脚本已在评审目录 scripts/（本轮核实在位）。
- 420→**422 用例**（+装配钉、+自动覆盖 manual 钉）；已部署：dist `b0eb7935…`→`3118cfdb…`（34 件），MCP 子进程重拉，加载冒烟过（纯代码变更，无 env/description 变更，无需 reload）。Minor-10（关闭态 description 与 M-A1 文案相抵）与 Minor-11（「所有者本人」判据）按复查席建议挂下次 description/技能批次。

### 2026-12-05 - web_clip 手工通道收口批（「今日变更」max 评审 1C/4I/9M + 技能 I-6）+ 12-04 三笔补账
- ✅ **补账（12-04 三笔，评审 M-5）**：① `3788fcd6` real-llm 测试缺省模型 `Qwen3.6-35B-A3B-UD-Q4_K_M.gguf` → `Qwen4-35B-A3B-4bit`（omlx 本地换型同批，env 可覆盖）；② `ebe85608` lt-teacher-tutor 回仓 12-04 live patch（手工通道 body 来源铁律 + 编造污染回滚路径）；③ `5632e211` web_clip 手工通道双缺口根治——来源闸 `fetchable_url` + urlhash 判重重定向（评审订正：**hash 判重在该提交里线上从未生效**，见下 C-1）。
- ✅ **收口批（本笔；评审报告 docs/superpowers/reviews/2026-12-05-todays-changes-max/）**：**C-1** `LlmWikiApiClient.listClipsDir` 经 `requestObject` 对顶层数组必抛，被 `findSameUrlClip` 静默吞成降级——hash 判重恒不生效、每次新收藏多一次必抛的 localhost GET；改走 `doFetch` + 只收文件项，client 级数组夹具测试 + 两份复现转正为回归钉。**I-1** 同题覆盖变体（手工 body 的标题 slug 撞既有抓取件 → 覆盖真实原文）→ 手工永不覆盖既有非 manual 页（零写入、回 `already`）。**I-2** 来源闸 fail-open（原放行全部 11 个错误码）→ 白名单 4 个内容级码（`empty_content` / `undecodable` / `too_large` / `bad_content_type`），`dns_failed` / `fetch_failed` 与 `ssrf_blocked` 等守卫码一律拒收，放行记探针错误码。**I-3** 降级无观测 → 记 stderr（类别 + status，不含 token）；手工通道判重辅助失败 fail-closed 回 `dedupe_unavailable`（自动通道维持降级）。**I-4** 测试缺口 → 非 `WebClipError` 上抛、自名排除、生产装配冒烟（`clipApiFace` + 假传输层）等钉。**Minor**：hash 命中后比对 frontmatter `source_url`（M-12）、多候选按 `clipped_at` 取最早、候选页缺失不算重复、正文不同则就地更新既有件（M-1/M-2）、探针独立 20s 预算（M-3）、`fetchable_url` 文案拆「给助手的指令 / 可转告老师」两句（M-4）、工具 description 与注释去掉「跳过取回直接入库」（M-5）。mcp-server 391→401→**420 用例**；收口批变异 F1b–F20 全杀（F2 为等价变异）。
- ✅ **技能 I-6（D8）**：`lt-teacher-tutor` SKILL 里「对生产库五面做单事务删除」的常驻条文迁到 `references/clip-pollution-rollback.md` 并加三道门（所有者本人在当前会话的口令 / 逐页读回取证 / 清单先回显确认），核心技能只留「自查发现污染默认动作 = 停下报告」；:59 / :61 / :66 订正（body 只准用户原样粘贴、查重指引去重、来源闸语义）。
- 🔧 **文档与杂项**：M-7 五个 real-llm 测试的 `OLLAMA_URL` 缺省 `192.168.1.50:8080`（已不通）→ 本地 omlx `127.0.0.1:8001`（与 `llm_providers` 本地 provider 同源）；M-9 CLAUDE.md mcp-server 计数 + 约束 4 重启手法按 launchd 探针实证改写（`kickstart -k` 不重读 plist；启动路径不改 venv）+ 新增约束 9（Hermes pm 快照与 memory 插件接线，I-7）；M-13 deploy 脚本 `MODEL_PREFERENCE` 首选补 `Qwen4-35B-A3B-4bit` + `ingest_pipeline.rs` 注释；D10 `lt-tutor/dry-run.md` 移出技能目录（仓源 ↔ live 的 `diff -rq` 恢复零输出）。
- 📄 **跨仓**：Hermes fork revert `b2ce09f3b4`（符号链接入 git 对 pm 快照无效，评审 I-5；revert `f1f33ea352` 已推），`memory_tencentdb` 改挂主 profile 与 lt-tutor 各自用户插件目录的符号链接（见硬约束 9）。

### 2026-12-03 - 日志巡检四修 + ingest 1308 用量上限根治（delayed 延迟重投）+ max 评审收口批
- ✅ **1308 用量上限根治**（0c451adf，all-failed 主路径——`succeeded_with_warnings` 中部分源失败仍走既有部分续传语义）：llm_stream 解析 429 body 的 zai 重置点（「限额将在 … 重置」北京时间按 +08:00 解读，解析失败一律 None 优雅降级）→ 新 `delayed` 状态（迁移 021：`run_at` TIMESTAMPTZ 列 + 部分索引）延迟重投、**不耗重试预算**；30s scheduler tick 扫到期重投、重启 recover 只捡到期（未到期原地不动）；合理性钳制（重置点 >5h31m 弃 marker 落退避档）+ `reset_marker`/`parse_reset_point` 同文件编解码对；web 面板双计数轮询（delayed 30s×1440=12h 兜底，不计入 5min 处理超时）；集成测试 `ingest_reliability_test` +5（真 PG+Redis，`#[ignore]`）
- ✅ **日志巡检三修**：① SKILL 周报工具表补齐 `wecom_userid` 必填 + 明示禁用 `teacher_tutor_video_search`（035dc69b，根因=表头「参数形状即完整形状」下漏列身份参数致周日周报 ~47% search 调用 -32602；首个验证点 2026-12-06 19:00 周报）；② MCP `training_overview`/`llm_wiki_search` 两处工具描述改写避开 Hermes 注入扫描误报 + 回归钉（556c2bef，测试逐条镜像 Hermes 全部 10 正则、变异实红）；③ ingest 限流重试改分钟级退避档 30s/2m/5m（0f9f91d7，秒级三连对 429 必然全数再撞）
- 🔧 **12-03 近期变更 max 评审收口批**（A 席 Ready Yes 0C/0I/8M + 协调者复核 3M，报告 docs/superpowers/reviews/2026-12-03-recent-changes-max/）：C-1 过期重置点臂 30s 固定值改**递增退避**（30s→60s→…→15min 封顶；记忆源 = error 列残留旧 marker，重投有意不清 error）；C-2 取消 delayed **即时生效**（tick 扫描 `OR cancel_requested`，等待期反悔不等 5h run_at）；M-2 tick 取消臂条件守卫（SELECT→UPDATE 窗口内 manual_retry 重投不被改写 cancelled）+ cancelled 行清 `run_at`；C-4 `mark_job_delayed` 去 `let _` 吞错留痕（失败留 running 待重启 recover 可见）；M-1 marker 解析先验 `is_rate_limited_job_err`；M-6 面板「delayed 不计 5min 超时」边界钉（149 处理跳贴上限 + delayed 恢复脚本，单计数器变异必红）；M-3 SKILL 表 `teacher_tutor_progress`/`teacher_tutor_item_complete` 补 wecom_userid 注记（同族残留清零）；M-4 集成测试共享库口径修正（结算 LPUSH 落测试 DB1 非生产等价，跑前自查 delayed=0）+ M-5 部署序钉（先 `sqlx migrate run` 再重启）；测试 mock 门 2601/182（+1）、mcp-server 391

### 2026-10-13 - ltutor-pptx v3 版式系统（guizang 方法论借鉴）+ 收口评审跟进
- ✅ **v3 版式系统**（f555173，guizang-ppt-skill 方法论借鉴、零代码搬运 AGPL 隔离）：锁定四版式 bullets/section/compare/image（坐标渲染器钉死、`effectiveLayout` 单一事实源 image>compare>layout>缺省，渲染/哈希/caps 三处共用）+ 预设主题 warm/ink（色板锁定不可自定义 hex）+ note 120→200 配结构化讲稿契约（目的｜讲解｜提问）+ `image_generate`（本机 ComfyUI）配图流程入 flow（先征同意、1376×768 横图、提示词四规则）；SKILL 白名单 19→20；caps 分版式（section ≤2×60、compare 栏 ≤4×60+栏标题 ≤12）；compare 进规范形哈希；测试 +6（版式推断/矛盾组合/分版式帽/混合版式真渲染清单断言/哈希轮换/note 边界），241 全绿
- 🔧 **收口评审（max 深度，1I/7M）fix-forward**：I-1 `layout:"compare"` 无 compare 漏网曾产出仅标题近空白页——补 fail-fast + 测试；M-1 section+image 副句静默丢弃——对称 fail-fast；M-2 schema bullets 描述补 image 版式传 []（忽略行为已被 v2 清单断言钉住）；M-3 调用纪律句纳入 `image_generate`；M-5 配图尺寸 1344×768（实为 7:4）→1376×768（32px 网格下最近 16:9）+ ComfyUI provider 耦合留痕；M-4 本条 CHANGELOG；M-6 记账勘误（+5 实为 +6）；M-7 部署时序观察记档（见下）
- 🔧 **部署序列（实测有效，后续复用）**：① `npm run mcp:build` → ② 重启网关 `launchctl kickstart -k gui/$UID/ai.hermes.gateway`（新 MCP 子进程加载新 dist；MCP schema `additionalProperties:false`，旧 dist 收新字段即 ToolArgumentError，故重启必须先于 SKILL cp）→ ③ SKILL/references 双份 cp 至 `~/.hermes/profiles/lt-tutor/skills/teacher-tutor/`（正文热读盘即生效；description 走懒缓存随下一次会话 prompt 构建刷新）；lt-tutor 专属 wecom adapter 的 `config validation failed` 启动警告为 multiplex 架构既有噪音（主 adapter 承载教师路由，10-02 报错进程正常收发坐实），勿据此判断通路故障

### 2026-09-15 - 视频学习任务（主管分享→回执→周报考核）全案收官 + 合并后跟进
- ✅ **全案交付**（计划 max 评审 Ready Yes → SDD T1-T6 → 终审 Ready Yes，feat 8cacd780..6d492596 并 main，终审报告归档 9d956134）：src-server 三读端点 member-role/media/search/roster（全 require_training_admin）；MCP 主管越权门——SUPERVISION_TOOLS 白名单分发层判定（仅 mismatch 查会话者角色、fail-closed 三臂、identity.ts 保持纯函数）+ video_search/roster_search 两工具（roster 反泄漏恰两键契约用断言钉死）+ 检索端点 404 转正常文本防熔断；SKILL §11 主管六步流（userid 只准来自 roster_search、建单不传 period_key 防 C1 同日异视频静默丢、按标题判重）+ §4.8 视频讨论 + 周报学习任务段；案 B pending 提示（plan_list/profile_get 尾 hint，零网关改动）；media/search 相关度排序（LOE 试跑大水漫灌生产修复 f1bee4f4）+ 序断言回归钉（cc5f5c10，评审唯一 Important）；T5 三 admin（Carina/Wendy/HuangZhengBo）+ T6 真人验收（分享→观看→complete→周报段全链）
- ✅ **合并后三跟进**（终审 Rec-2/Rec-3 + Minor 记档，用户指令逐次修掉）：① plan_create 主管 override 前目标 member-role 预查——不在名册即拒（正常文本防熔断+引导回 roster_search）/查询失败 fail-closed 抛错，user/system 路径零往返，根除猜错 userid 被服务端自动 bind 脏档案（4571463e，mcp 179/179 绿+SKILL 双份部署+网关重启）；② t6gate_ 前缀收编 SWEEPS users 扫描——registration_gate_test 注册残留存量 12 行一轮收清归零（b4eac867，training 24/24 绿）；③ 本笔 CHANGELOG 补账 + 终审报告「合并后跟进」处置表（7 条编号 Issue 全落点）
- 🔧 主动通知维持现状（主管转发链接给老师，教师下次使用时见提醒），Hermes Case A push 未实施——用户裁定；另：手动 fire 的 cron 周报结构上不投递（detached 进程无 WeCom 通道，delivery_outcome=failed），真投递以周日 19:00 builtin 班次为准

### 2026-09-15 - /t/ 播放检查点心跳化 + max 评审 fix-forward
- ✅ **心跳化**：早检点（10s 或 5% 时长先到先发、仅 25% 前有效，36a31efb）+ 每 60s 真实播放一条检查点（acc 口径——seek 前跳不触发、暂停不计时）+ ended；25/50/75% 稀疏 marks 撤除（352bc749）——续播粒度 25% → 1 分钟，预算≈时长/60+2 条（/play 独立桶 60/min 实占 ~1/min）；已部署 live 并真机验收。动机：真机验收 13s 短观看无续播点、5 分钟观看只能续到 25%（36a31efb 曾只垫地板检点，用户复核指正未达「加密」本意）
- 🔧 **max 评审（Ready: Yes，0C/1I/5M）fix-forward**：I-1 早检点地板对齐——客户端阈值改 `Math.min(10, Math.max(5, d*0.05))`，与服务端 resume 噪声过滤 `pos >= PLAY_CHECKPOINT_FLOOR_S` 双端共用一常量（此前 ≲90s 短视频早检点取整 <5 落库即被吞、观看 <60s 无心跳=零续播点）；M-3 阈值常量 format! 注入模板+数值断言单测（跨端阈值交互不再只靠形状断言）；M-1 rate_limit /play 注释旧「≤4 beacon」口径更新为心跳化实况；M-5 模块头补 /play 端点与限流条目（M-4 卸载尾段 visibilitychange flush 留档不修）

### 2026-09-15 - ingest_queue 环境红定谳根修：集成测 Redis 钉 DB1
- ✅ **集成测 Redis 隔离根治**：setup_test_app 统一压平 redis_url DB 序号为 /1（pin_test_redis_db 无段追加/带段覆写幂等 + 6 断言守卫单测，c9e7c2c1）——定谳根因=DB0 是 live 队列，launchd src-server 的 ingest/research worker 无限超时 BRPOP `ingest:queue`/`research:queue`，测试入队 job 被抢真跑/断言 LLEN 归零即环境红；ingest_concurrency_test 旧「手工 REDIS_URL=.../1 必守」口径收编进代码不再依赖 env
- 🧪 全量验证绿：ingest_queue 3 连×2 + 全套件 lib 377+集成 127 + ignored ingest_reliability 8 + ingest_concurrency 11 零失败；跑测全程 DB0 LLEN 恒 0 live 无扰；DB1 无消费者，残留条目跨轮无害累积（文档化已知取舍）

### 2026-09-15 - AGENTS.md 收编 + CHANGELOG 补账
- ✅ **AGENTS.md(=CLAUDE.md)**：版本 0.6.10→0.6.11+fork、Last Updated 09-14、CI 门用例数实测刷新（2394+/174 文件）、快速入口补 safe_resolve 现行口径、硬约束新增 #8 摄取 license 红线（ECE CC BY-NC 禁商用不可整库摄取）（09b0f00d）
- 📄 CHANGELOG 补齐 2026-08-23→09-14 缺口（本笔，13 笔战役）

### 2026-09-14 - 降噪+去重防线（PR #8）+ CI 存量红修复（PR #9）+ LT 全库质检收官
- ✅ **降噪+去重防线**：merge inflation watch 搬 merge_stats+阈值收紧 100%/20KB（51a8d06b）+ dedup-skip/零页源结构化计账+全跳过告警（67ba179b）+ 修复性重投 SOP（f32792d6/f6e91717/0fb49a06）+ succeeded_with_warnings 认终态三处齐改（1dff0b4b）——立项源自 1829 条虚增实锤分解（去重仅 999 页/45% 跨批重复）；计划评审三轮（2bfe8b7e/c69ad6cb/d6418bad）后 SDD 实施，PR #8 并 15dfdedc、双半边部署验证生效
- ✅ **CI 存量红两簇修复（PR #9）**：safe_resolve 祖先上溯——缺失中间目录不再 500（85c620ae，base 自 ecb675a0 随项目创建落盘）+ transcriber 标点测试注入 deps.apiKey 破 CI key 门短路；跟进 8e1d7fd8 函数文档对齐两分支实现、ada7bd4e `..`叠缺失段 500→400 BadRequest + 穿越单测真踩上溯分支硬断言
- 🔧 **三轮 launchd 重载均 live 冒烟实证**（手签 JWT 差分探针：list 缺失 /wiki 500→200+[]、DELETE wiki/none.md 500→404、sub/../../x 重载前后 500→400）；CI 含 PG+Redis job 全绿
- ✅ **LT 全库质检+七项修复收官**（live 数据运维）：测试残渣 2123→1397、12 孤儿章闭合（重投先删 ingested_files 行），库终态 16,004 页
- 🧪 safe_resolve 单测×4（缺失中间目录差分/穿越两形态 400 断言）；max 评审全部 Issues/Minors 关闭

### 2026-09-13 - 概念合并清理闭合 + LOE 师训批 + Think 系列收官
- ✅ **概念合并清理专项闭合**：touch-guard 触达守卫通用化——expected_pool 构造固化入工具（466b4b69，触达误报三连根修）
- ✅ **LOE 师训批（21 源）**：240 页/零静默跳过（f3e2a04d）+ 检索别名 loe（223f827c）；Think 教材 2e 09-13 系列收官（剩余项不摄，回访信号=教师检索 miss）
- ✅ /t/ 断点续播：play_progress 回读 data-resume 注入（290a972e）；Tier-2 See-Also 写入方 + P1.5 空页定题批（37b898fc）
- 🔧 Hermes 上游 2948 切换：教师 MCP 工具三层根因全修 + 周报 cron 三关 + blocked_config 收口（跨仓，live 验收）

### 2026-09-12 - 概念合并清理 S1/S2 甄别器 + /t/ 播放遥测部署 + 护栏 v2
- ✅ **概念合并清理专项**：charter r2.1+put_page 空 fm 根治（5b6fabad）→ S1 甄别器（title 归组类型无关+双 prompt+plan-builder 桥 07a4ae12，评审跟修 c609785c）→ S2 Tier-1 跨命名空间甄别器（f5eb7360）+ cmd_merge 同形改写守卫（ef3e1c81）
- ✅ **/t/ 播放遥测+watched 投影**：migration 020（4336997b）+ play_progress 事件面——看完/扫一眼可区分（0d45d322），09-12 部署 020 记账齐；计划评审三段 Approve（25e61e28）
- ✅ 护栏 v2：incoming sources 只保路径形态 + citations 出口（801f9869）；relocate_citations 非数组标量 coerce 保原值（50d38c5b）
- 📄 视频学习任务（主管分享）实施计划 40a2df1e 待评审；ECE 两 BookDir 入库随批（检索别名 ece/1000h 041e4de2）

### 2026-09-11 - sources 归因修复大专项（§五~§十一全链）
- ✅ **根因链**：step2 模板示例教出 source.md 占位符（81e81028）→ 写循环 sanitize_sources 兜底（5ce91986/1c4a7619）→ 存量 backfill-sources.py 三 tier 匹配回填（干跑/执行双模 5ae6167d，jsonb null 兼容 1a1cb394，备份批间换行 217ad544）
- ✅ 未决批辅助 enrich-unresolved（rank-2 证据底稿 c4e7baba）+ 出生窗口约束解析器（CJK 感知评分 ccd52240）+ embed-attribution（771cc95a）；§五~§七 行动项收口（da80f45a/3162cc27/6bf05b05）
- ✅ I9 显示名 sources 确定性映射 v1/v2（7e9c72e5/d831850e）+ v3/v4 四族收割（1ef49e33/39f12e0e/48a4a35e）；--verify 诚实分账+假通过洞封堵（11697142/5afc7a65）
- 🔧 MCP read_file 双形态根修——search 返回的 wiki 虚拟路径可读（4cab471a，已部署）；学案/导图渲染 ENOTEMPTY 根修（进程组击杀 e1c77e2b）+ 教材缩写检索别名（7a949c52）
- 📄 方案评审收口：C1/C2 阻断项+I1-I9+M1-M9 全核实并入（7cfa471c）

### 2026-09-10 - 教师工具两件套：思维导图 v2 markmap + 学案海报
- ✅ **teacher_tutor_mindmap**（12 号）：v1 graphviz→v2 markmap 渲染（graphviz 自动回落 1cf7f6eb）+ 两轮评审跟修（d0a09e7a/ca633f70）
- ✅ **teacher_tutor_worksheet 学案海报**（13 号，混合路径 Chrome 截图 3074306b）+ 评审 C-1/I-* 跟修（14d16a91）+ 学案设计参考附件（b0cb0b4c）+ nature 主题视觉升级（e4ca5374）+ 标题/题号确定性清洗（6cd289f6/7ab360cb/cfddb87f）
- 🔧 存量 HEVC 批转收官（教室 Win10 hvc1 事故兜底；全库 hvc1 零 hev1）

### 2026-09-08/09 - 概念图谱红链根治 + /tmp 存储元数据死链根除 + 转写质量批
- ✅ **红链根治**：wiki-cleanup 三批工具（红链回填/实体合并/迷你残渣，干跑+备份纪律 5ab5c542）+ 合并口同降级（557fdf6f）+ LLM 语义甄别 adjudicate-merge（thinking disabled 防截断+断点续跑 5e483074）+ scaffold-purge（95d47b3d）——红链回本底 0.01%，评审复验 Approve
- ✅ **/tmp 存储元数据死链根除**（ecb675a0）：create 路由按 project_base 记录、default.json 指真实根——Mac 重启清 /tmp 事故系列收口；**此后项目 base 随创建即落盘**（files 端点语义前提变更点）
- ✅ 转写：课例中文摘要跨语言检索锚（39ff42dc）+ abstract-backfill 38 页存量回填（b1362c77）+ 守门人工复核出口 TRANSCRIBER_GATE_ALLOW（b6e51322）+ 退化守门循环证据下限（fffa98b8）
- ✅ embed 批次四件套加固（分批双帽+逐页回落+收官对账 aa1fadbe）+ embed-backfill 存量缺向量回填（7b0065be）
- 🔧 bind 身份大小写归一——Wendy/wendy 双档案根修（bd8907bd）；put_page 形参 frontmatter 并集落库（f6bbb59a）

### 2026-09-06/07 - LAN 双路径同 URL 分流 + llm-wiki-admin + 图片→听力音频 + admin-tool-guard
- ✅ **校内直连/校外隧道同 URL 双路径**：dnsmasq 分支 spec（a16f5d43）→ 部署工件+runbook（f8be8bda）→ Caddy 转系统级 LaunchDaemon（特权端口 root 盲点 29f9ee94）→ Phase A/B 评审收口（8676c6a3）→ 真机验证回写（教师手机直连全链+蜂窝回归+延迟 A/B 数据 ae42bd69）+ dnsmasq bogus-priv（21b32931）——09-06 收官零遗留
- ✅ **llm-wiki-admin 管理面 server**：training_overview 一跳答管理问题（7195fac2）+ 过滤器两边界+渲染清洗（727ad125）+ 总览时间戳 Asia/Shanghai 渲染（3317ae69）
- ✅ **teacher_tutor_listening_audio**：图片→听力音频工具 + SKILL 流程 6（4776384d）；计划 r2 Approve with fixes 收口（e760dc18）
- ✅ **admin-tool-guard**：pre_tool_call 守卫拦 terminal 直查师训管理数据（d4ed9f86）+ 评审五项收口（10f47906）
- 🔧 SKILL 会话延续：快速路径 session_search+白名单 13（c18019b9/3d95bce7）；转写窗级退化守门+幻觉清单扩容（a87ac4a9/43808df9）

### 2026-09-05 - 教师周报开办链 + 检索 rerank opt-out
- ✅ **周报开办链**：开办脚本路由/platforms/任务三件事原子幂等（df8482de）+ 自动开办巡检+record_ask 校验（5f523b77）+ 排程周日 19:00（65b46a40）+ 去头尾包装/带名称呼（fd874222）+ display_name 回落 wecom_userid（67409cb3）+ 评审两轮跟修（14f766e1/6e9b7a81）+ 停发名单 N1 运营裁定（bf356afb）
- ✅ search `?rerank=false` opt-out——教师 MCP 搜索砍 6s 延迟税（839b0a34）+ 评审 M1/M2（f658e226）

### 2026-09-02 - 直播回放批两热修
- 🔧 LLM 调用 900s 总超时兜底（e9e6fb8a）+ bigmodel thinking 关闭+step2 零块观测防线（d7378ed4）——直播回放批零页源根修

### 2026-08-30 - ingest 并发化全案（设计→实施→终审，已并已部署）
- ✅ **两段分离**：生成段 buffered(N)+channel 并发、归并段按源序串行（6b07a75e）+ Phase1Output/dispatch 去重进度计数不变量纯函数（12423bd5）+ 429/限流归 transient（8aeb1f85）+ 配置面/并发度 clamp（b82a9e7c）
- 🧪 路由 stub 基建+并发正确性/确定性归并/N=1 等价/取消 drain 三用例/resume 隔离/429 瞬态（48575d36/acc4f919/05553b14）；web 摄取面板 stage 中文映射（5046319b）
- 📄 设计 r1/r2 Approve（98a0a195/2b9c745e/b9b78601）+ 计划评审 4I+M-3 收口（12cd3077/de7b323b）；集成测 Redis DB1 隔离裁定（e40be6f9，live worker 共库抢跑实证）

### 2026-08-27~29 - 转写管线强化批 + lt-tutor 问卷收敛
- ✅ 标点/切章管线切 glm-5.3-flash（bf5802a5）+ 并发转写 --concurrency（e1d6c448）+ --dir 目录子串白名单（c3219ad6）+ Whisper 幻觉过滤（转写层+存量净化 ea6684a7）+ 回填 --base-url 绕行 contentFilter（c7b93abc）
- 🔧 评审 Important+Minor 三项收口（467becf2）；lt-tutor 问卷三修：去任教科目题/年级多班问法/grade_levels 三学段枚举（59f169d5/ab46fd05/d80356fa）

### 2026-08-24~26 - 视频语义重切 + web Files/Links 补齐 + 标点管线全链 + v0.6.11 上游合并
- ✅ **语义重切 rechapter**：摄取链接入 LLM 话题切章、失败回落机械 300s 不阻塞（0ad6430a）+ 存量重切脚本（预检门逐字节一致才动 03a032c3）+ 评审两轮收口（cuts 快照持久化堵复活通道/90s 超时/50 章上限 f1a838df/e67c8b07）
- ✅ **web 端 Files/Links 补齐批**：Sources 卡片解析并入存储 raw 清单（9ff5a6af）+ Links 面板可用三修（f85d3bbf/e15aaa02/1875630e）+ Files 树副标签显示衍生页标题（9cbfd68a/d422d72e/42e59c73/db291d09）+ list_dir 排序对齐桌面语义（3887f52d）+ 阅读区键盘滚动/中文首行缩进（8994b290/0e62e7ad）+ 存储源前缀读写同源（be62858d）
- ✅ **标点管线全链**：转写正文标点恢复+语义分段与存量回填（ec3e689d）+ 块级密度门堵偷懒回显（c210a2b8/7e66e11a）+ 偷懒重试预算 2→4→8 枪（408b4efd/d7f133b7）+ 回填三处一致性缺口评审 I1-I5（104f547a/b8a5b914）——239 页回填放行
- ✅ upstream v0.6.11 合并 + release（e8082119）；媒体签名严格三段式验签（M1 兼容回落移除 a6f69489）；embedding 端点 Bearer 鉴权（omlx 08-26 强制 b2d2d1a2）+ Debug 脱敏（5008e42b）；slug 规则中文化 CJK 进文件名（fe8f11d5）；MCP wecom_userid schema 隐去防弱模型抄示例值（d3612e73）

### 2026-08-22 - LT 师训系统 M3（身份会话级绑定 + overview + 周报 cron + 技术债收敛）
- ✅ **身份会话级绑定（结构性根治 prompt 注入冒用）**：Hermes `_meta` 身份戳（tools/call 注入会话身份，agent 线程捕获 + strict 读取）+ mcp-server `resolveIdentity` 三态硬闸（用户模式/系统模式/两类硬拒 fail-closed，10 工具接闸，wecom_userid schema 放开可选）——三层 live 证实（meta 实弹/SKILL 4 拒/协议探针 S1-S3）
- ✅ **GET /api/v1/training/overview**：管理总览（require_training_admin 常量时间比较、三预聚合子查询、items_7d 周报口径）+ weekly `period_key` 服务端自算（ISO 周收口，杜绝 LLM 手算；400 含 expected_period_key 改口重试）
- ✅ **周五周报 cron**：SKILL 流程⑤（系统模式编排）+ per-teacher job（分钟 cksum(uid)%15 散列错峰 09:00-09:14，deliver wecom 单聊直推）+ `weekly-report-register.sh`（add/list/remove/fire）；幂等 live 三证；T9 实测 cron catch-up 单次补跑——补跑双通道语义回写 spec §5.3
- ✅ **技术债两批（r3 收编）**：items cap/409 文案/归档事件闸/非对象不缓存/beacon+/s/ 限流 429/registration fail-closed/withinWindow 含端/healthSrc 降级链路/重试收窄/PUBLIC_T_BASE 必填/回滚原子化/teardown SWEEPS
- 🔧 **T8 E2E 三热修**：SKILL 清单视频优先硬规则（39e42b69）/章节小数秒解析（0f7b542b）/read_file 404 改正常返回防 Hermes 熔断误伤（990eac2b）——安卓 OPPO PHJ110/Android 13 HEVC 原件直播成功（M4 转码退役依据）
- ✅ **计划外：wiki 中文化批次**（止血→577 页翻译 v2/v3→2 页污染根因修复（关 thinking）→全量审计 LLM 保真 4.87/流利 4.92→标题收口（英文 title 25 全为品牌）→23 页非 slug 收编，图 650→633）+ 恢复工具/收编工具 105 测试
- ✅ **计划外：upstream v0.6.10 试合并草稿**（merge-upstream-trial 05ac9031：40 冲突全解 + 8 处语义破损修复，三套测试绿，待正式合并）
- ✅ **T9 重启演练**：自愈链 9/9（reboot→容器 47s→launchd 全起→隧道/omlx/iogpu→inbound 15.5s 回复）+ cron catch-up 实测（停机盖过触发→起后 5s 自动补跑）
- 📄 **灰度 runbook**（`docs/superpowers/deploy/m3-gray-runbook.md`：3-5 教师加白/每日 5 分钟观察/一周退出判据/异常处置）
- 🧪 src-server lib 269 + integration 107/107 · mcp 54/54 · transcriber 130 · E2E v3 live 全绿（冷启动/对抗三连/鉴权矩阵/周报三连 fire）
- 📈 验收：`docs/superpowers/specs/m3-acceptance-2026-08-22.md`（计划外中文化与 upstream 试合并单列切割；偏差与遗留逐项披露）

### 2026-08-20 - LT 师训系统 M2（learning 域 + 企微通道 + 基础设施）
- ✅ **服务端 learning 域**：migration 014（plans/items/events + period_key 部分唯一）、JWT typ 隔离（access/plan_link 互斥）、training API（profile/events/progress/plans/link/complete + 事件投影：单调守卫/幂等/归属 404）
- ✅ **/t/ 教师落地页**：view 事件同事务、seen 双粒度 beacon（Option\<Json\> 空 body 兼容）、XSS 五字符转义先转义后 linkify、媒体签名 fingerprint 三段式（Rust/TS 双锁向量）、`playsinline` 三连（iOS 企微 WebView 必需）、**/s/ 短链**（303 现签跳转，根治 LLM 转发截断）
- ✅ **MCP teacher-tutor 工具组**：src-server 形态 10 工具、TeacherCredentialStore（600/原子写/single-flight/bind 自愈）、BASE_URL fail-fast
- ✅ **Hermes 企微通道**：lt-tutor profile（platform_toolsets 白名单）、owner keep-route 路由防劫持、SKILL.md 四流程 + 身份硬规则 + 对抗 dry-run、deploy.sh 四态（含字节级回滚）
- ✅ **基础设施**：/ingest 项目鉴权 + /t,/media,/s 日志脱敏、launchd 保活（src-server/cloudflared/omlx-8001/iogpu-42GB）、重启自愈链（Docker 登录项 + unless-stopped）
- ✅ **前置收编**：step1 max_tokens 32000 + usage/截断日志 + 解析失败自动重试（瞬态兜底）、transcripts/ 命名空间守卫、bind advisory lock、compose prod 真实可启动（try_parsing/with_list_parse_key）、夜窗重转 48/48 + ingest 48/48（首批全量）
- 🧪 cargo lib 242 + integration 98 · vitest 123 · mcp node --test 27 · E2E live 全链（iPhone 真机播放/完成投影/白名单拒绝/鉴权矩阵）
- 📈 验收：`docs/superpowers/specs/m2-acceptance-2026-08-20.md`（偏差与残余风险逐项披露）

### 2026-06-15 - 日志系统阶段 2/3 完成 + 级别持久化
- ✅ **阶段 2 — 请求追踪传播 + Error 桌面通知**
  - 前端 `invokeTraced` 封装（`src/lib/invoke-traced.ts`，自动注入 UUID v4 trace_id，空串防御）
  - 后端核心命令 `#[instrument]`（fs/embedding/vectorstore，spawn_blocking 命令用 `Span::current().enter()` 跨线程传播）
  - Error 通知：`NotifyLayer`（自定义 tracing Layer）捕获所有 ERROR，经 `run_on_main_thread` 调度（macOS 主线程安全），10s 时间窗口去重，设置开关
  - 依赖：`tauri-plugin-notification` + 手写 `Switch` 组件（非 radix）
- ✅ **阶段 3 批次 A — console 迁移 + 采样**
  - 前端 202 处 `console.*` → Logger Facade（46 文件，唯一例外 main.tsx 的 initLogger catch）
  - 时间窗口采样器（`shouldSampleAt` 纯函数 + `shouldSample` 包装，默认 Infinity 关闭，ERROR 免疫）
- ✅ **阶段 3 批次 B — read_log_file 命令 + 应用内查看器**
  - `read_log_file` 命令（分页 JSONL 读取，逻辑反序，级别/关键字/trace_id 后端过滤）
  - `LogsSection` 查看器（设置新章节：级别 toggle chip + 关键字搜索 + trace_id 过滤 + 分页 + ERROR 高亮）
- ✅ **级别持久化**（补齐阶段 2 缺口）：`set_log_level` 写入 app-state.json，`init_logging` 启动恢复（重启不丢失）
- 📊 新增文件：logging/{config,notify_layer}.rs、invoke-traced.ts、error-notification-config.ts、logs-section.tsx、switch.tsx
- 🧪 测试：前端 1415 + 后端 logging 35 个测试全通过
- 📈 设计/计划/验证文档：`docs/superpowers/`（阶段 2 + 阶段 3 批次 A/B）

### 2026-06-14 - 日志系统阶段 1 实施
- ✅ 新增统一日志基础设施（前端 Logger Facade + 后端 tracing Layer）
- 📊 前端：`src/lib/logger.ts` + `logger-types.ts` + `src/commands/logging.ts`
- 📊 后端：`src-tauri/src/logging/`（types/router/manager/mod 四文件）
- 🔧 配置 UI：`logging-config.tsx` 集成在 GeneralSection
- 🔧 已迁移：62 处 `eprintln!` → tracing 宏（保留 fs.rs 测试 7 处）
- 🧪 测试覆盖：11 个自动化测试全通过（前端 7 + 后端 4）
- 📈 新增 `## 关键特性 / 9. 日志系统` 章节

### 2026-04-13 12:30 - 深度补捞完成
- ✅ 完成阶段 C 深度补捞，覆盖率从 95% 提升到 98%
- 📊 深度分析 118 个文件，35 个模块
- 🔧 完善核心算法文档（四信号相关性、Louvain、多阶段检索）
- 🎯 补充架构洞察（数据流、性能优化、错误处理）
- 📈 更新索引到最新状态

### 2026-04-13 - 初始化AI上下文文档
- ✅ 创建完整的 AI 上下文文档体系
- 📊 记录项目架构、技术栈和核心功能
- 🔧 提供开发指南和 AI 使用建议
- 🎯 明确模块职责和文件组织结构

