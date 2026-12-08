# LLM Wiki

> 跨平台桌面应用（React 19 + Tauri v2 + Rust），把文档自动转化为结构化、互联的知识库。
> 基于 Andrej Karpathy 的 [llm-wiki.md](https://gist.github.com/karpathy/442a6bf555914893e9891c11519de94f) 设计模式——Human curates, LLM maintains。

**Version**: 0.6.13+fork · **Last Updated**: 2026-12-08 · **Project Type**: Desktop (Tauri v2) + 独立服务端 (src-server) + MCP Server

---

## 🗺️ 快速导航

具体内容拆到子文档，按主题查阅：

| 主题 | 文档 | 内容 |
|------|------|------|
| 🏗️ 架构与模块 | [architecture.md](docs/architecture.md) | 项目愿景、技术栈、架构图、模块结构图、模块索引、目录结构 |
| 🚀 开发指南 | [development.md](docs/development.md) | 环境要求、开发/构建、Chrome 扩展、测试策略、编码规范 |
| 🤖 AI 使用指引 | [ai-guide.md](docs/ai-guide.md) | 两步摄取、四信号相关性、Louvain、多阶段检索、数据流、关键文件、常见任务 |
| 🔑 关键特性 | [features.md](docs/features.md) | 摄取、图谱、搜索、Deep Research、Web Clipper、多格式、审核、日志等 9 大特性 |
| 📋 变更记录 | [CHANGELOG.md](docs/CHANGELOG.md) | 版本变更日志 |
| 🔗 相关资源 | [resources.md](docs/resources.md) | 设计灵感、技术文档、外部服务、许可证、致谢 |
| 🖥️ 服务端 | [src-server/](src-server/) | 独立 axum + Postgres 服务（API + web 同源 :8080），自带 workspace/迁移/docker-compose |
| 🔌 MCP Server | [mcp-server/](mcp-server/) | `llm-wiki-training`（教师工具面）+ `llm-wiki-admin`（training_overview 只读），TypeScript |
| 🛠️ 运维脚本 | [tools/ltutor/](tools/ltutor/) | Python：admin-tool-guard 守卫、教师周报开通等 |
| 📐 计划与评审 | [docs/superpowers/](docs/superpowers/) | 实施计划 / spec / 评审报告 / 部署 runbook 落盘区；Hermes 集成文档在其 hermes/ 子目录 |

---

## ⚡ 快速入口

- **技术栈**：React 19 + Tauri v2 (Rust) + LanceDB + Milkdown + sigma.js + Zustand
- **启动开发**：`npm run tauri dev`（前端热重载 1420）
- **测试**：`npm run test:mocks`（CI 门，2601 用例 / 182 文件）/ `npm run test:llm`（真模型，慢）/ `npm --prefix mcp-server test`（423 用例）/ `cargo test` ×3 条（根 / src-tauri / src-server，见硬约束 1）
- **核心文件**：`src/lib/ingest.ts`（两步摄取）/ `wiki-graph.ts`（图谱 + Louvain）/ `search.ts`（多阶段检索）/ `graph-relevance.ts`（四信号相关性）
- **Rust 后端**：`src-tauri/src/commands/`（fs / project / search / vectorstore 等）+ `api_server.rs`（本地 HTTP API）+ `clip_server.rs`（Web Clipper）
- **服务端**：`src-server/`（axum + Postgres docker :5433；API + web 同源 :8080；launchd `wiki.src-server`）。files 端点路径安全 = `services/storage.rs::safe_resolve`，现行口径：缺失中间目录祖先上溯（base 随项目创建即落盘）、`..` 叠缺失段 400 穿越、base 缺失/真 IO 错 500。检索查询日志 `search_query_logs`（迁移 022，12-06 起 live）：`/api/v1/search` 路由层 best-effort 异步落一行（query / 调用方标签 / 命中数 / 前几条 / 延迟），调用方看 `X-Wiki-Client` 头（eval 流量据此排除；只记成功请求、无保留/清理策略）；查询报告 `tools/eval/query_report.py`
- **MCP**：`mcp-server/` → `llm-wiki-training`（`TRAINING__PROJECT_ID` 绑定项目）+ `llm-wiki-admin`

## ⚠️ 硬约束（改代码前必读）

1. **三个互不相通的 cargo workspace**：根（members 仅 `crates/llm-wiki-parser`，`exclude` src-tauri/src-server）、`src-tauri/`（Tauri 应用）、`src-server/`（llm-wiki-server）。cargo 门禁必须分跑三条：根 `cargo test --workspace` + `cd src-tauri && cargo test` + `cd src-server && cargo test`——根 workspace **不编译桌面侧**，漏跑 src-tauri 会放过跨文件类型断裂（2026-10-24 合并评审 Critical 教训：page_embedding 调 fork 3 参签名、根门禁全绿却编译即炸）。
2. **src-server 集成测试连 live PG**（docker 5433 = 生产库），跑集成测试前知情；其中的 `insert_round_trips_and_cleans_up`（`--ignored` 门控）会往 live PG **写一行再删**——跑带它的集成测试=对该表做一次真实的写+清。**带新迁移时的手工部署顺序**：先 `sqlx migrate run`（幂等，已应用即跳过；对旧二进制新增表/索引无害）→ 再重启 src-server（launchd `wiki.src-server`）；回滚靠每日 04:30 备份（迁移一般无反向版）。
3. **web 部署**：同源 :8080 必须 `npm run build:web`（dist 运行时读盘）——纯前端改动 build:web 即完成部署；web/desktop 双门控（WEB-1 型）别被桌面侧重构吞掉。**前端产物按形态分流：web（`--mode web`）落 `dist/`，桌面（`npm run build`/`build:desktop`/`tauri build`）落 `dist-desktop/`——`dist/` 是 :8080 静态根，桌面构建写进去即把线上静默换成桌面形态（2026-11-24 实锤，11-25 结构性根治）；`tauri build` 不重建 mcp-server（bundle 只读拷贝检出的 `mcp-server/`，那是 Hermes live 进程入口）。回归钉 `src/lib/build-form.test.ts`，上游合并吞掉分流即红。**
4. **MCP 非热生效**：改 mcp-server 后必须 `npm run mcp:build`。变更怎么到达消费方（Hermes 网关）分两种（2026-12-01 读 fork 源码 + 部署实证）——**代码变更**：杀旧 MCP 子进程即可，网关按需重拉时用同一 command/args 重新启动，即加载新 dist；**env 变更**（`mcp_servers.*.env`）：杀子进程无效——网关重拉 stdio 子进程复用登记时的旧配置（fork 的 `MCPServerTask.run()` 一直用启动时的 config 字典，`_refresh_remote_config` 只对 HTTP 类重读 config.yaml），必须在该 profile 的会话里发 `/reload-mcp` 或重启网关。**工具 description / schema 变更同理**：网关把 tools/list 落盘缓存在 `~/.hermes/cache/mcp_schema_cache.json`（按 server 名 + 连接配置指纹；**`llm-wiki-training` 条目 `ttl_ms: 0`，磁盘缓存读口 `get_cached_entry` 对其恒判过期——真正陈旧的是网关进程内的工具注册**，2026-12-05 复查订正），杀子进程不刷新进程内注册——须 `/reload-mcp` 或重启网关触发一次 live connect 刷新。**重启网关两种手法（2026-12-05 launchd 探针实证）**：未改 plist 时 `launchctl kickstart -k gui/$(id -u)/ai.hermes.gateway` 即可（SIGTERM → 宽限 → SIGKILL → 重拉，命令阻塞到重拉完成）；**改过 plist（解释器、env）必须 `launchctl bootout` 后等到 `launchctl print` 回 113 再 `bootstrap`**——`kickstart` 不重读 plist，`bootout` 异步返回、旧实例未退净时 `bootstrap` 报 `5: Input/output error`。**web_clip 与代理 TUN Fake-IP**：本机代理开 TUN Fake-IP 时系统 resolver 对外网域名一律答 `198.18.0.0/15` 假地址，`teacher_tutor_web_clip` 的 SSRF 守卫（正确地）100% 拦成「这个链接我不能安全访问」——不是网关拦截、不许放行 `198.18.0.0/15`、不许绕行；解法是 MCP 侧 env `WEB_CLIP_UPSTREAM_DNS=https://223.5.5.5/resolve`（上游 DoH 取真实地址后仍过同一道门 + 钉 IP 直连），**主 profile 与 `lt-tutor` profile 的 `llm-wiki-training` env 都要配**；查因看 `mcp-stderr.log` 的 `[teacher_tutor_web_clip]` 行（2026-12-01）。手工直入受 `TRAINING__ALLOW_MANUAL_CLIP=1` 硬门控（缺省关；只配在主 profile）。
5. **SKILL 热部署**：`docs/superpowers/hermes/lt-tutor/SKILL.md` 双份 cp 即生效（仓源 + `~/.hermes/profiles/lt-tutor/skills/teacher-tutor/SKILL.md` 运行副本）；`references/` linked 流程文件目录一并双份 cp（skill_view linked_files 按需加载）。**生效语义（2026-11-29 对 Hermes fork `2da13543a3` 源码核实，取代旧「需重启网关」「以 snapshot 核验」两句）**：① **正文 / references** 经 skill_view 每次调用现读盘——cp 即生效、无需重启，但已加载过旧正文的会话历史里仍是旧文，直到模型再调一次 skill_view；② **索引 / description / 触发词**：进程内 LRU 的键含每个 SKILL.md 的文件签名，文件一变、下一次 prompt 构建即重建——**对新会话即时生效；已开的延续会话逐字重放首回合存下的系统提示（一致性判定只比 model / provider / session id / cwd），要到 `/new`、`hermes sessions refresh-prompts` 或该会话的压缩边界才换新索引——重启网关既不必要也不保证生效**（重启后它仍是延续会话，还与硬约束 7 的周报窗意图相抵）；③ **部署核验以仓源 ↔ live 的字节比对为准**（`diff -rq` / sha256）——profile 快照 `~/.hermes/profiles/lt-tutor/.skills_prompt_snapshot.json` 只在该 profile 下一次新会话构建时重写、每次 `skill_manage` 变更都会删它、manifest 不含 `external_dirs` 挂进来的技能，**不能当部署成功的判据**（要看某会话实际拿到的索引，查会话库里存的系统提示：immutable 只读、只做子串包含判断、不出正文）。**回滚必须 git revert 仓源后随常规部署，禁止只回写 live 副本**——并行会话的一次例行双份 cp 就会把只回写 live 的回滚打回（收口评审 I1）。**双份 cp 之前先 `diff -rq` 仓源 ↔ live**：live 另有技能策展器与 `skill_manage(patch)` 两个写入方，live 较新就先回仓再部署，否则会把 live 独有改动打回（2026-11-28 策展器写入差点被盖，11-29 评审 I-8）。**全局技能 `lt-teacher-tutor` 已收编（2026-11-26）**：仓源 `docs/superpowers/hermes/lt-teacher-tutor/`（整目录）↔ live `~/.hermes/skills/lt-teacher-tutor/`，部署/回滚同上款纪律。**它的加载面是主 profile 的全部会话来源（cron / oneshot / IM，不止教师 DM）**；教师 profile 经 `skills.external_dirs` 扫到同一目录，只靠 `~/.hermes/profiles/lt-tutor/config.yaml` 里**不入仓**的 `platform_disabled.wecom: [lt-teacher-tutor]` **按名**禁用——**禁改目录名 / frontmatter `name`；改 description 前先确认该条仍在；从 lt-tutor config 备份恢复后必须复查**（11-29 实测 7 份备份均无此条）；该禁用只对带平台 hint 的会话生效，**cron 回合不受约束**（11-29 实测周报回合 24/24 索引着它）。
6. **git 纪律**：`git add` 禁 `-A`；提交前必查 `git branch --show-current`（本仓库有并行会话共存，分支会被切走）；**进公开仓的内容一律用合成标识**——真实教师/学生 id 不进测试夹具、不进文档、不进提交信息（12-08 评审 I-3 后成文；归档评审材料同样化名）。
7. **密钥不进仓不回显**（bootstrap.env / 各 .env / launchd plist 各有落点）；launchd 改动 bootout 完全退出后再 bootstrap；重启 src-server/Hermes 避开周日 19:00-20:00 教师周报窗（错峰槽位：任务分布在 19:00-19:59 各分钟、随教师数增长）。
8. **摄取红线**：ECE 语料（人人都能用英语）为 CC BY-NC——禁商用、不可整库摄取；其余外部语料摄取前先核 license。
9. **Hermes 网关跑的是 pm 快照，不是 fork 检出**：live 代码来自 `~/.hermes/installs/<hash>/environments/<hash>/workspace`（`pm install` / `run_tests.sh` 自动 provisioning 时从检出整体重拷）；`pm/workspace.py::_copy_core_inputs` **无条件排除符号链接**、与 git 跟踪状态无关——往检出里放链接或未跟踪文件当接线，下一次新 generation 即静默丢失（fork `b2ce09f3b4` 因此 revert）。**外部插件的持久落点 = 各 profile 自己的用户插件目录**（`~/.hermes/plugins/`、`~/.hermes/profiles/<p>/plugins/`，pm 不触碰）：`memory_tencentdb` 在主 profile 与 `lt-tutor` 两处各有一条符号链接指向 TencentDB-Agent-Memory 源仓的 `MemoryCore/hermes-plugin/memory/memory_tencentdb`（2026-12-05 起；解析顺序 bundled → user → project → pip entry point，见 `plugins/memory/__init__.py::find_provider_dir`；经链接 `_discover_gateway_cmd()` 能解析回源仓自动发现 `MemoryCore/src/gateway/server.ts`，plist 的 `MEMORY_TENCENTDB_GATEWAY_CMD` 只是显式覆盖）。**任何 pm 新 generation 后三查**：① 两条 `plugins/memory_tencentdb` 链接在且目标可解析（pm venv 下 `find_provider_dir('memory_tencentdb')` 须解析到**用户插件目录**路径 `…/plugins/memory_tencentdb`——bundled 优先，只验「非空」会漏掉快照 bundled 副本未移除的回归，2026-12-05 复查订正）；② 网关平台插件全连（`Gateway running with 3 platform`、无 `Failed to load plugin`——12-03 conda 宿主 × py314 committed tree 混血 ABI 事故）；③ 首个记忆回合后 `~/.hermes/logs/memory_tencentdb/` 有写入、agent.log 无 `recover` / `no gateway command configured` 警告。
10. **tools/eval 评测 harness 的钥匙与窗口（2026-12-08 起）**：wiki 侧令牌走**专用评测账号**（`~/kb-eval/auth.json`，0600；环境变量 `WIKI_TOKEN` 可覆盖；缺省**不再**回落共享工具账号 `svc-transcriber` 的 `login_default()`——每次登录会在 `refresh_tokens` 落一行，夜间入口父进程登录一次、批尾 `logout()` 把那行吊销；评测账号的行与生产账号分离，积累可单独清）；LLM 侧与生产**共用 `ZAI_API_KEY` 和同一 5 小时额度窗**（真要独立 LLM 钥，入口是给评测进程设 `ZAI_API_KEY`——仓内没有 EVAL_* 钥变量），夜间批 23:53 起、默认 200 分钟截止，与 04:10 / 05:00 生产 cron 同窗——额度被挤占的回落路径已知（1308 → Qwen4 / omlx）。题集与产物在仓外 `~/kb-eval/`（读数不进会话、不进记忆——盲审）；**不发写语句、不写 kb-storage / dist**（PG 会话只读兜底拒 DDL / 大对象导入，但 set_config、pg_read_file、txid_current 在只读会话仍放行——防手滑的闸，不是安全边界），不重启任何服务。L2 / L2 冒烟 / 手工直调 `l2_pilot.py` 都走批准门（`~/kb-eval/questions/APPROVED`，支持可选 `until` 截止日期——过期或写法不合法视同未批准；手工试跑才用 `--allow-unapproved`）。
11. **Hermes 主配置的 Qwen4 思考泄漏修复在 live 配置里（不入仓，2026-12-08 条款）**：主 profile 配置的 `agent.reasoning_overrides: {Qwen4: none}` 是决定性修复的一半——缺失时 Hermes 回落同发顶层 `reasoning_effort:high`，omlx qwen4_moe 见字符串 effort 即丢 `enable_thinking`，思考从未关过（泄漏出口 = omlx `ThinkingParser.finish()` 恢复分支把未闭合思考当 content 发出；另一半修复 = Hermes 守卫 `a766fe63a8`，入仓）。**恢复 / 重装 / 迁移主配置后必须复查该键仍在**；真签名看网关日志 `reasoning_config resolved: {'enabled': False}` 行（`extra_body resolved` 证明不了）。
