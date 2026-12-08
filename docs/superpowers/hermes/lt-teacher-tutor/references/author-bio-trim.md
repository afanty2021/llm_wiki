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
3. **经 API 改正文以触发重嵌**：页面正文走 `tools/wiki-cleanup.py` 的 `put_page`（乐观锁
   GET → sha 同跳过 → PUT if-match；frontmatter 键以 GET 现值补全）写**截断后的全文**——
   src-server 的 `update_page`（pages.rs）对新正文自动重嵌（`embed_page`），wiki_pages 与
   embeddings 向量行一次到位。**不要**用裸 SQL strpos 直改 `wiki_pages.content` 或手删
   `embeddings` 行——那会留下与新正文不一致的陈旧向量（12-05 首例是 DB 直改，当时未走
   API；D6 起固定走 API）。

## 步骤

1. 备份：kb-storage 源件复制到 `~/kb-dumps/<主题>-<日期>/`，页面现 content 存档同处。
2. 截断 kb-storage 源件（`sources/clips/<slug>-<urlhash8>.md`）到分隔符前——源件是重摄取
   时的正文来源，必须与库内一致。
3. `put_page` 写截断后的全文（门 3）——`llm_wiki_read_file` 回读验收尾段无简介。
4. 汇报：裁了哪篇、备份在哪、read_file 验收结果。

已裁实例：辅音模型背单词法一文（`~/kb-dumps/zhengxinmin-bio-trim-20261205/`）。
