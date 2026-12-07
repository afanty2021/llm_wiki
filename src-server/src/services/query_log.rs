//! 查询日志（L3 评测）：把 `/api/v1/search` 的每次外部检索记一行。
//!
//! 用途：「同一问题一周被问几次」、低分 / 零命中查询清单、给评测题集提供真题来源。
//! 只在路由层记——服务内部对 [`crate::services::search::hybrid_search`] 的直调
//! （`retrieve_context` / deep research）不经过这里。
//! 写入 best-effort：[`record`] 把行 spawn 出去，失败只 warn，不碰检索响应的延迟与结果。
//! `client` 取请求头 `X-Wiki-Client`（评测 harness / 以后的 MCP 带显式标签），没有则按 User-Agent 粗分。

use crate::db::DbPool;
use crate::services::search::SearchResponse;
use axum::http::HeaderMap;
use serde_json::{json, Value};

/// 落盘的结果条数上限（web 默认 limit 20；再多对分析没有增量）。
const MAX_STORED_RESULTS: usize = 20;
/// query 落盘上限（字符）。生产查询都在几十字以内，截断只为防异常长输入撑大表。
const MAX_QUERY_CHARS: usize = 2000;

#[derive(Debug, Clone)]
pub struct SearchLogEntry {
    pub project_id: i32,
    pub user_id: i32,
    pub client: String,
    pub user_agent: String,
    pub query: String,
    pub query_chars: i32,
    pub rerank: bool,
    pub result_limit: i32,
    pub mode: String,
    pub result_count: i32,
    pub results: Value,
    pub token_hits: i32,
    pub vector_hits: i32,
    pub latency_ms: i32,
}

/// 请求侧已知、响应里没有的信息。
#[derive(Debug, Clone, Copy)]
pub struct SearchLogMeta {
    pub project_id: i32,
    pub user_id: i32,
    /// 调用方没有显式 `rerank=false` 就算请求了精排（provider 解析失败时实际会回落 RRF，响应不变）。
    pub rerank_requested: bool,
    pub limit: usize,
    pub latency_ms: u64,
}

pub fn user_agent(headers: &HeaderMap) -> String {
    headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .chars()
        .take(200)
        .collect()
}

/// 调用方标签：显式 `X-Wiki-Client` 优先（只留字母数字与 `._-`、截 40 字），否则按 User-Agent 粗分
/// （MCP server 是 Node 进程，fetch 的 UA 含 `node` / `undici`；浏览器以 `Mozilla/` 开头）。
pub fn classify_client(headers: &HeaderMap) -> String {
    if let Some(tag) = headers
        .get("x-wiki-client")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')).take(40).collect::<String>())
    {
        if !tag.is_empty() {
            return tag;
        }
    }
    let ua = user_agent(headers);
    if ua.starts_with("Mozilla/") {
        "web".into()
    } else if ua.contains("node") || ua.contains("undici") {
        "node".into()
    } else if ua.is_empty() {
        "unknown".into()
    } else {
        "other".into()
    }
}

/// 把一次检索的响应整理成待插入的行（纯函数，便于单测）。
pub fn build_entry(meta: SearchLogMeta, client: String, user_agent: String, query: &str, resp: &SearchResponse) -> SearchLogEntry {
    let query: String = query.chars().take(MAX_QUERY_CHARS).collect();
    let results: Vec<Value> = resp
        .results
        .iter()
        .take(MAX_STORED_RESULTS)
        .map(|r| json!({ "path": r.path, "title": r.title, "score": r.score }))
        .collect();
    let mode = serde_json::to_value(resp.mode)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| "unknown".to_string());
    SearchLogEntry {
        project_id: meta.project_id,
        user_id: meta.user_id,
        client,
        user_agent,
        query_chars: query.chars().count() as i32,
        query,
        rerank: meta.rerank_requested,
        result_limit: meta.limit as i32,
        mode,
        result_count: resp.results.len() as i32,
        results: Value::Array(results),
        token_hits: resp.token_hits as i32,
        vector_hits: resp.vector_hits as i32,
        latency_ms: meta.latency_ms.min(i32::MAX as u64) as i32,
    }
}

pub async fn insert(pool: &DbPool, e: &SearchLogEntry) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO search_query_logs (project_id, user_id, client, user_agent, query, query_chars, rerank, \
         result_limit, mode, result_count, results, token_hits, vector_hits, latency_ms) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
    )
    .bind(e.project_id)
    .bind(e.user_id)
    .bind(&e.client)
    .bind(&e.user_agent)
    .bind(&e.query)
    .bind(e.query_chars)
    .bind(e.rerank)
    .bind(e.result_limit)
    .bind(&e.mode)
    .bind(e.result_count)
    .bind(sqlx::types::Json(&e.results))
    .bind(e.token_hits)
    .bind(e.vector_hits)
    .bind(e.latency_ms)
    .execute(pool)
    .await
    .map(|_| ())
}

/// 异步落一行；任何失败只 warn（表不存在、FK、连接问题都不该冒泡到检索响应）。
pub fn record(pool: DbPool, entry: SearchLogEntry) {
    tokio::spawn(async move {
        if let Err(e) = insert(&pool, &entry).await {
            tracing::warn!("search query log write failed (search itself unaffected): {}", e);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::search::{SearchMode, SearchResult};

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(
                axum::http::HeaderName::from_lowercase(k.as_bytes()).unwrap(),
                axum::http::HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    }

    fn resp(n: usize) -> SearchResponse {
        let results = (0..n)
            .map(|i| SearchResult {
                path: format!("concepts/p{i}.md"),
                title: format!("p{i}"),
                snippet: String::new(),
                title_match: false,
                score: 1.0 / (i as f64 + 1.0),
                vector_score: None,
                images: vec![],
            })
            .collect();
        SearchResponse { mode: SearchMode::Hybrid, results, token_hits: 7, vector_hits: 5 }
    }

    fn meta() -> SearchLogMeta {
        SearchLogMeta { project_id: 614, user_id: 42, rerank_requested: false, limit: 5, latency_ms: 1234 }
    }

    /// 显式标签优先，且被清洗：只留字母数字与 `._-`，截 40 字。
    #[test]
    fn explicit_client_header_wins_and_is_sanitized() {
        assert_eq!(classify_client(&headers(&[("x-wiki-client", "eval"), ("user-agent", "Mozilla/5.0")])), "eval");
        assert_eq!(classify_client(&headers(&[("x-wiki-client", "mcp training; drop table")])), "mcptrainingdroptable");
        let long = "a".repeat(60);
        assert_eq!(classify_client(&headers(&[("x-wiki-client", &long)])).len(), 40);
        // 标签清洗后为空 → 回落 User-Agent 分类
        assert_eq!(classify_client(&headers(&[("x-wiki-client", "!!!"), ("user-agent", "Mozilla/5.0")])), "web");
    }

    /// 没有显式标签时按 UA 粗分：浏览器 / Node / 其它 / 空。
    #[test]
    fn falls_back_to_user_agent_class() {
        assert_eq!(classify_client(&headers(&[("user-agent", "Mozilla/5.0 (Macintosh) Safari")])), "web");
        assert_eq!(classify_client(&headers(&[("user-agent", "node")])), "node");
        assert_eq!(classify_client(&headers(&[("user-agent", "undici")])), "node");
        assert_eq!(classify_client(&headers(&[("user-agent", "curl/8.4.0")])), "other");
        assert_eq!(classify_client(&HeaderMap::new()), "unknown");
    }

    /// UA 截 200 字符；非 UTF-8 头按空处理而不是 panic。
    #[test]
    fn user_agent_is_truncated_and_tolerates_bad_bytes() {
        assert_eq!(user_agent(&headers(&[("user-agent", &"x".repeat(300))])).len(), 200);
        assert_eq!(user_agent(&HeaderMap::new()), "");
    }

    /// 行字段逐一映射：mode 小写、results 截到上限且只留 path/title/score、query 截到上限。
    #[test]
    fn build_entry_maps_fields_and_caps_results() {
        let e = build_entry(meta(), "eval".into(), "python-urllib".into(), " 支架是什么 ", &resp(30));
        assert_eq!(e.project_id, 614);
        assert_eq!(e.user_id, 42);
        assert_eq!(e.client, "eval");
        assert_eq!(e.mode, "hybrid");
        assert!(!e.rerank, "rerank=false 的请求记为未请求精排");
        assert_eq!(e.result_limit, 5);
        assert_eq!(e.result_count, 30, "result_count 记真实返回数，不随落盘上限截断");
        assert_eq!(e.token_hits, 7);
        assert_eq!(e.vector_hits, 5);
        assert_eq!(e.latency_ms, 1234);
        assert_eq!(e.query, " 支架是什么 ", "query 原样落盘（含首尾空白），分析时再规范化");
        assert_eq!(e.query_chars, 7);
        let rows = e.results.as_array().unwrap();
        assert_eq!(rows.len(), MAX_STORED_RESULTS);
        assert_eq!(rows[0], json!({ "path": "concepts/p0.md", "title": "p0", "score": 1.0 }));
        assert!(rows[0].get("snippet").is_none(), "snippet 不落盘（体积大、可从页重取）");
    }

    /// 默认（不带 rerank 参数）记为请求了精排；keyword / vector 模式照记。
    #[test]
    fn build_entry_reflects_rerank_default_and_mode() {
        let m = SearchLogMeta { rerank_requested: true, ..meta() };
        let mut r = resp(1);
        r.mode = SearchMode::Vector;
        let e = build_entry(m, "web".into(), String::new(), "q", &r);
        assert!(e.rerank);
        assert_eq!(e.mode, "vector");
        r.mode = SearchMode::Keyword;
        assert_eq!(build_entry(meta(), "web".into(), String::new(), "q", &r).mode, "keyword");
    }

    /// query 超长截到 2000 字符，query_chars 与截断后的长度一致。
    #[test]
    fn build_entry_truncates_long_query() {
        let q = "题".repeat(5000);
        let e = build_entry(meta(), "web".into(), String::new(), &q, &resp(0));
        assert_eq!(e.query.chars().count(), MAX_QUERY_CHARS);
        assert_eq!(e.query_chars as usize, MAX_QUERY_CHARS);
        assert_eq!(e.results, Value::Array(vec![]));
        assert_eq!(e.result_count, 0);
    }

    /// 需 PG（docker 5433 = 生产库）且 migration 022 已应用：插一行、读回核对、按 id 删掉，不留残渣。
    /// cargo test --lib query_log -- --ignored
    #[tokio::test]
    #[ignore = "requires PG (live, 5433) with migration 022 applied"]
    async fn insert_round_trips_and_cleans_up() {
        if std::env::var("JWT__SECRET").unwrap_or_default().is_empty() {
            std::env::set_var("JWT__SECRET", "integration_test_secret_not_for_prod_32b");
        }
        let cfg = crate::config::AppConfig::from_env().expect("from_env");
        let pool = sqlx::postgres::PgPoolOptions::new().max_connections(2).connect(cfg.database_url()).await.unwrap();
        let project_id: i32 = sqlx::query_scalar("SELECT id FROM projects ORDER BY id LIMIT 1").fetch_one(&pool).await.unwrap();
        let user_id: i32 = sqlx::query_scalar("SELECT id FROM users ORDER BY id LIMIT 1").fetch_one(&pool).await.unwrap();
        let before: i64 = sqlx::query_scalar("SELECT count(*) FROM search_query_logs").fetch_one(&pool).await.unwrap();
        let entry = build_entry(
            SearchLogMeta { project_id, user_id, rerank_requested: false, limit: 5, latency_ms: 42 },
            "selftest".into(), "cargo-test".into(), "query log selftest 行", &resp(2));
        insert(&pool, &entry).await.unwrap();
        let row = sqlx::query_as::<_, (i64, i32, i32, String, String, bool, String, i32, i32, serde_json::Value)>(
            "SELECT id, project_id, user_id, client, query, rerank, mode, result_count, latency_ms, results \
             FROM search_query_logs WHERE client = 'selftest' ORDER BY id DESC LIMIT 1")
            .fetch_one(&pool).await.unwrap();
        let (id, pid, uid, client, query, rerank, mode, result_count, latency_ms, results) = row;
        assert_eq!((pid, uid), (project_id, user_id));
        assert_eq!(client, "selftest");
        assert_eq!(query, "query log selftest 行");
        assert!(!rerank);
        assert_eq!(mode, "hybrid");
        assert_eq!(result_count, 2);
        assert_eq!(latency_ms, 42);
        assert_eq!(results.as_array().unwrap().len(), 2);
        sqlx::query("DELETE FROM search_query_logs WHERE id = $1").bind(id).execute(&pool).await.unwrap();
        let after: i64 = sqlx::query_scalar("SELECT count(*) FROM search_query_logs").fetch_one(&pool).await.unwrap();
        assert_eq!(before, after, "自测行必须删干净");
    }
}
