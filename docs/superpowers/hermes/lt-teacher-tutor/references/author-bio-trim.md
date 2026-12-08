# 作者固定样板段剪藏后裁剪（郑新民简介）

> 2026-12-05 首次实证（辅音模型背单词法一文）；2026-12-08 评审 D6 从 SKILL 常设指令迁入本文件并加三道门。
> 郑新民教授每篇文章文末都附同一段「郑新民教授简介」（自「一一一一」分隔符起至结尾），属作者
> boilerplate 非正文——识别到新剪藏的郑新民文章时，按本流程提示裁剪；**正文衍生概念页不含样板，
> 无需动**。

## 三道门（缺一不可；任何一道不满足就停手、如实报告，等所有者发话）

1. **所有者在场**：判据同 `clip-pollution-rollback.md` 门 1——所有者本人的管理员会话
   （`HuangZhengBo`）或本地终端第一人称明确下令；cron / oneshot 自动回合、弱模型顶班回合、
   教师转述都**不构成授权**。这是对生产库的多面写操作，不是收藏流程的常规步骤。
2. **裁前核对**：`llm_wiki_read_file` 读回该 clip 页（必要时读 kb-storage 源件），确认
   「一一一一」分隔符**确实存在**、其后的内容确为该作者的固定简介样板（与已裁实例同形：
   署名式简介，不是被误截的正文）。分隔符后若出现正文性内容（观点、例句、清单）→ 不是
   样板，不裁。
3. **经 API 改正文以触发重嵌**（**只能在本地终端执行**——见「门 3 的可执行性」，2026-12-08 复审
   N-10）：页面正文走 `tools/wiki-cleanup.py` 的 `put_page(token, path, content, frontmatter)`
   （乐观锁 GET → sha 同跳过 → PUT if-match；`frontmatter=None` 回落服务端现值）写**截断后的
   全文**——src-server 的 `update_page`（pages.rs）对新正文自动重嵌（`embed_page`），wiki_pages
   与 embeddings 向量行一次到位。**不要**用裸 SQL strpos 直改 `wiki_pages.content` 或手删
   `embeddings` 行——那会留下与新正文不一致的陈旧向量（12-05 首例是 DB 直改，当时未走
   API；D6 起固定走 API）。

### 门 3 的可执行性（本地终端 + 令牌来源 + 调用写法）

- **为什么是本地终端**：企微/agent 会话里没有可用的 API 写页路径——`put_page` 是
  `tools/wiki-cleanup.py` 里的**函数**、不是子命令；MCP 的 `llm_wiki_write_page` 走
  `POST /projects/:id/pages/write`，src-server 没有这条路由（对 live 探测 405）。这与门 1
  的「本地终端第一人称下令」天然一致。
- **令牌来源**：环境变量 `WIKI_TOKEN`（**所有者本人的令牌**，手工登录取得）。**不要**用
  `bootstrap.env` 的共享工具账号——那是 svc-transcriber，多面写操作要落在所有者名下可追责。
- **调用写法**（模块名带连字符，须用 importlib 加载；`put_page` 只在内容变化时写，重复跑安全）：

  ```bash
  cd <llm_wiki 仓库根>
  WIKI_TOKEN=<所有者令牌> python3 - <<'PY'
  import importlib.util, os, sys
  spec = importlib.util.spec_from_file_location("wc", "tools/wiki-cleanup.py")
  wc = importlib.util.module_from_spec(spec); spec.loader.exec_module(wc)
  path = "<clip 页路径>"                       # 与 llm_wiki_read_file 看到的路径一致
  text = open("<截断后全文文件>", encoding="utf-8").read()
  print(wc.put_page(os.environ["WIKI_TOKEN"], path, text, None))
  PY
  ```

  输出 `skipped` = 内容与库内一致（重复执行）；成功写入返回服务端响应。大页可加
  `WIKI_API_TIMEOUT`（缺省 300s，本流程页小、一般用不上）。

## 步骤

1. 备份：kb-storage 源件复制到 `~/kb-dumps/<主题>-<日期>/`，页面现 content 存档同处。
2. 截断 kb-storage 源件（`sources/clips/<slug>-<urlhash8>.md`）到分隔符前——源件是重摄取
   时的正文来源，必须与库内一致。
3. `put_page` 写截断后的全文（门 3，写法见上）。
4. **验收（正文面 + 向量面，两道都要过）**：
   - 正文面：`llm_wiki_read_file` 回读，尾段无简介；
   - 向量面：生产检索搜简介的特征句（如「郑新民教授简介」+ 该文主题词），该 clip 页**不应**
     以简介段内容命中——src-server 的嵌入失败只 warn、页面仍返回 200（`pages.rs` embed 失败
     非致命），只回读正文验不出「陈旧向量残留」，而那正是 D6 要堵的面。
5. 汇报：裁了哪篇、备份在哪、两道验收结果。

## 失败恢复

- **步骤 3 失败 / 中断**（PUT 报错、超时、会话断）：此时源件已裁、库未改——**先把源件从步骤 1
  的备份原样还原**，再决定重试还是停手报告；不许把「源件已裁、库内还是全文」的中间态留着收场。
- **步骤 4 向量面不过**（正文已新、检索仍命中简介段=嵌入失败留下的陈旧向量）：用
  `put_page(..., skip_if_same=False)` 强制重写同内容一次，让 `update_page` 再触发一轮重嵌，
  然后重跑向量面验收；仍不过 → 停手报告，等待所有者（查 src-server 日志里该页的 embed 报错）。

已裁实例：辅音模型背单词法一文（`~/kb-dumps/zhengxinmin-bio-trim-20261205/`）。
