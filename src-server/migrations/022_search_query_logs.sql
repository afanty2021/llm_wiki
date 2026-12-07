-- 022: search_query_logs —— 查询日志（2026-12-06 所有者裁定「做查询日志」）。
-- 只记 /api/v1/search 路由层的外部检索（MCP llm_wiki_search / web 搜索框 / 评测 harness）；
-- 服务内部对 hybrid_search 的直调（retrieve_context / deep research）不经路由、不落此表。
-- 用途：「同一问题一周被问几次」、低分 / 零命中查询清单、给评测题集提供真题来源。
-- 隐私：query 原文落在运营方自己的库（与 learning_events.payload.question 同口径），只存 user_id 数字标识；
-- client 列区分调用方——评测 harness 带 X-Wiki-Client: eval，分析时排除。
-- 写入 best-effort（spawn 出去、失败只 warn），不影响检索响应。

CREATE TABLE IF NOT EXISTS search_query_logs (
  id BIGSERIAL PRIMARY KEY,
  project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
  user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  client VARCHAR(40) NOT NULL DEFAULT 'unknown',
  user_agent VARCHAR(200) NOT NULL DEFAULT '',
  query TEXT NOT NULL,
  query_chars INTEGER NOT NULL,
  rerank BOOLEAN NOT NULL,
  result_limit INTEGER NOT NULL,
  mode VARCHAR(16) NOT NULL,
  result_count INTEGER NOT NULL,
  results JSONB NOT NULL DEFAULT '[]',
  token_hits INTEGER NOT NULL DEFAULT 0,
  vector_hits INTEGER NOT NULL DEFAULT 0,
  latency_ms INTEGER NOT NULL,
  created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
CREATE INDEX IF NOT EXISTS idx_search_query_logs_project_time ON search_query_logs (project_id, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_search_query_logs_project_query ON search_query_logs (project_id, query);
