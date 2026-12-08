use axum::{
    extract::{Query, State},
    Json,
};
use serde::Deserialize;
use crate::{AppState, AppError};
use crate::middleware::project_guard::check_project_access;
use crate::services::search::{self, SearchResponse, DEFAULT_RESULTS, MAX_RESULTS};
use crate::services::query_log;

#[derive(Deserialize)]
pub struct SearchQueryParams {
    pub project_id: i32,
    pub query: String,
    pub limit: Option<usize>,
    /// 显式关 LLM 精排（`rerank=false`）→ 直接 RRF 序。延迟敏感调用方
    /// （教师 MCP llm_wiki_search，每回合 3-5 次 × ~6s LLM 往返）用；
    /// 不带时行为不变（web UI / deep research 保持精排）。
    pub rerank: Option<bool>,
}

pub fn search_routes() -> axum::Router<AppState> {
    axum::Router::new().route("/", axum::routing::get(search_handler))
}

/// 「这次调用要不要 LLM 精排」的唯一判定：缺省=要（web UI / deep research 保精排），
/// 只有显式 `rerank=false` 才关（教师 MCP 每回合 3-5 次的延迟敏感调用，`?rerank=false`）。
/// provider 门与查询日志的 `rerank_requested` 字段必须同源走这里——12-07 评审 M-10：
/// 之前两处各写一遍布尔式，拿掉查询日志整段或翻转其中一处都不会红（无任何测试触及）。
pub fn rerank_requested(rerank: Option<bool>) -> bool {
    rerank != Some(false)
}

/// GET /api/v1/search?project_id=&query=&limit=&rerank=  → 统一 hybrid 搜索（自动 keyword/vector/hybrid）
pub async fn search_handler(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Query(params): Query<SearchQueryParams>,
) -> Result<Json<SearchResponse>, AppError> {
    let (user_id, _team_id) = check_project_access(&state, &headers, params.project_id).await?;
    if params.query.trim().is_empty() {
        return Err(AppError::ValidationError("query is required".into()));
    }
    let limit = params.limit.unwrap_or(DEFAULT_RESULTS).min(MAX_RESULTS);
    // 解析 LLM provider；失败 → None（hybrid_search 走 RRF fallback，不阻断）。
    // rerank=false 的显式 opt-out 同样置 None——下游 `if let Some(provider)`
    // 天然跳过精排，复用既有 fallback 路径（亚秒级）。
    // 归因日志走 info 级（跟进修 I1）：live 默认 INFO（config.rs），debug 不可见。
    // 两种日志形态：显式 opt-out / provider 解析失败（未配置亦落此形态，靠错误文本区分）。
    let provider_box = if !rerank_requested(params.rerank) {
        tracing::info!("search rerank skipped: explicit opt-out (rerank=false), project={}", params.project_id);
        None
    } else {
        crate::services::llm_stream::provider_for_project(&state, params.project_id)
            .await
            .map_err(|e| {
                tracing::info!("search rerank skipped: provider resolution failed, project={}: {}", params.project_id, e);
                e
            })
            .ok()
    };
    let provider_ref: Option<&dyn crate::services::llm_stream::StreamChatProvider> =
        provider_box.as_deref();
    let started = std::time::Instant::now();
    let resp = search::hybrid_search(
        &state.db,
        &*state.vector_store,
        &state.config.search,
        state.config.embedding.as_ref(),
        &state.http,
        params.project_id,
        &params.query,
        limit,
        provider_ref,
    )
    .await?;
    // 查询日志（L3）：best-effort 异步落一行，不改变上面的响应。
    query_log::record(
        state.db.clone(),
        query_log::build_entry(
            query_log::SearchLogMeta {
                project_id: params.project_id,
                user_id,
                rerank_requested: rerank_requested(params.rerank),
                limit,
                latency_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            },
            query_log::classify_client(&headers),
            query_log::user_agent(&headers),
            &params.query,
            &resp,
        ),
    );
    Ok(Json(resp))
}

#[cfg(test)]
mod tests {
    //! 查询日志路由接线的唯一可离线钉（12-07 评审 M-10 / 12-08 复审收口批）：
    //! `rerank_requested` 是 provider 门与日志 `rerank_requested` 字段的共同来源，
    //! 评审变异 LW-M4（`!= Some(false)` → `== Some(true)`，把缺省「保精排」翻成
    //! 「缺省不精排」）在这里必红。`query_log::record` 的接线本身需要真连接池，
    //! 无 PG 单测不可达——整段删除型变异（LW-M1）记档在评审账与处置记录，
    //! 下一次动本文件时抽 trait 收口。

    use super::rerank_requested;

    #[test]
    fn default_keeps_rerank() {
        // 缺省（不带 rerank 参数）= 保精排；LW-M4 型翻转变异的杀手用例
        assert!(rerank_requested(None));
    }

    #[test]
    fn explicit_true_keeps_rerank() {
        assert!(rerank_requested(Some(true)));
    }

    #[test]
    fn explicit_false_opts_out() {
        // 教师 MCP 的延迟闸：只有显式 false 才关
        assert!(!rerank_requested(Some(false)));
    }
}
