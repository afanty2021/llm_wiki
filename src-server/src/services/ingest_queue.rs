// services/ingest_queue.rs
// ingest job 数据模型 + 入队/查询/进度更新 helper。
// 所有 job 详情只存 PG（不存 redis）。redis 仅做触发队列（ingest:queue list）。

use sqlx::Row;
use uuid::Uuid;
use crate::{AppError, AppState};

/// 状态机转移规则（纯函数，单测用）。非法转移 → None。
/// 实际转移由 mark_* 函数命令式执行；此函数固化 §4 规则供测试 + 文档。
pub fn next_status(current: &str, trigger: &str) -> Option<&'static str> {
    match (current, trigger) {
        ("pending", "claim") => Some("running"),
        ("running", "succeeded_clean") => Some("succeeded"),
        ("running", "succeeded_with_warnings") => Some("succeeded_with_warnings"),
        ("running", "cancel") => Some("cancelled"),
        ("running", "transient_retry") => Some("pending"),
        ("running", "fail") => Some("failed"),
        // 1308 用量上限延迟重投：worker 命中带重置点的限流 → delayed（不耗重试预算）；
        // 到期由 30s 调度 tick（requeue_due_delayed）或重启 recover_pending 捡起。
        // delayed 不在 Redis 队列里 → 直接 claim 永不发生（非法转移走 _ => None）。
        ("running", "delay") => Some("delayed"),
        ("delayed", "delay_elapsed") => Some("pending"),
        ("delayed", "cancel") => Some("cancelled"), // 等待期 cancel_requested，到期 tick 结算
        ("failed", "manual_retry") => Some("pending"),
        ("cancelled", "manual_retry") => Some("pending"),
        ("delayed", "manual_retry") => Some("pending"),
        _ => None,
    }
}

/// job 级瞬态错误判定（spec §6.1）。瞬态 → 自动重试候选。
pub fn is_transient_job_err(e: &AppError) -> bool {
    match e {
        AppError::DatabaseError(_) | AppError::RedisError(_) | AppError::IoError(_) => true,
        AppError::LlmApiError(msg) => is_transient_msg(msg),
        // redis 命令错现映射为 InternalError（如 cache_step1_result），按 message 特判
        AppError::InternalError(msg) => {
            let m = msg.to_lowercase();
            // r1 G-1：all-failed join 文本含 "Rate limited" → 瞬态（同上，"rate limit" 承重）
            m.contains("redis") || m.contains("connection refused") || m.contains("timeout") || m.contains("connect")
                || m.contains("http 429") || m.contains("api error 429") || m.contains("rate limit")
        }
        AppError::Cancelled => false,
        _ => false,
    }
}

fn is_transient_msg(msg: &str) -> bool {
    let m = msg.to_lowercase();
    // 两种 5xx 报文格式：embedding.rs 用 "HTTP {status}"；LLM streaming（LlmError::ApiError Display）用 "API error {status}"
    // r1 G-1：429/限流归瞬态——批量 429 经 all-failed 路径以 InternalError 到达
    // worker（含 "Rate limited"，429 在 llm_stream.rs:207 前置映射，不走
    // "API error 429"）；"rate limit" 是承重模式，不可精简（spec §7）。
    m.contains("http 5") || m.contains("api error 5") || m.contains("timeout") || m.contains("connect") || m.contains("connection")
        || m.contains("http 429") || m.contains("api error 429") || m.contains("rate limit")
}

/// 限流判定（job 级退避分档用）：三模式与 is_transient_* 同源（"rate limit" 承重——
/// 429 在 llm_stream.rs 前置映射 RateLimited，不以 "API error 429" 形态出现）。
pub fn is_rate_limited_job_err(e: &AppError) -> bool {
    let msg = match e {
        AppError::LlmApiError(msg) | AppError::InternalError(msg) => msg.to_lowercase(),
        _ => return false,
    };
    msg.contains("http 429") || msg.contains("api error 429") || msg.contains("rate limit")
}

/// job 级瞬态重试的退避时长（attempt = 当前 retry_count）。
///
/// 非限流瞬态沿用 embedding::backoff_delay（1s/2s/4s——为「连接被拒毫秒级撞满 3 次
/// 预算」设计，queue-reliability spec §6.2）。限流单独分档 30s/2m/5m：429 归入瞬态
/// （ingest-concurrency spec §7，r1 G-1）时沿用了这组秒级退避，但限流的恢复窗是
/// 分钟级（zai 1302 速率限制 / 并发突发 429），秒级三连重试必然全数再撞——
/// 2026-12-02 clip ecbf2309 实证：8 秒内四次全拒后永久 failed，而教师端 clip 时
/// 已收到「收藏成功」。5h 用量上限（1308）不进本分档：错误文本带机器可读重置点
/// （llm_stream 429 body 解析 → reset_marker），worker 走 mark_job_delayed 延迟重投、
/// 不耗预算；本分档兜底无重置点的 1302/突发 429。默认单消费者，退避期间队列阻塞
/// （每 job 最长 7.5 分钟）——限流期间后续 job 同样会撞，接受。
pub fn job_retry_delay(e: &AppError, attempt: u32) -> std::time::Duration {
    const RATE_LIMIT_SECS: [u64; 3] = [30, 120, 300];
    if is_rate_limited_job_err(e) {
        return std::time::Duration::from_secs(
            *RATE_LIMIT_SECS.get(attempt as usize).unwrap_or(&RATE_LIMIT_SECS[2]),
        );
    }
    crate::services::embedding::backoff_delay(attempt)
}

// ── 模型 ──

#[derive(Debug, Clone, sqlx::FromRow, serde::Serialize)]
pub struct IngestJob {
    pub id: Uuid,
    pub project_id: i32,
    pub created_by: Option<i32>,
    pub source_paths: Vec<String>,       // sqlx 自动 TEXT[]→Vec<String>
    pub status: String,
    pub stage: Option<String>,
    pub progress: i32,
    pub error: Option<String>,
    pub result: Option<serde_json::Value>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub started_at: Option<chrono::DateTime<chrono::Utc>>,
    pub finished_at: Option<chrono::DateTime<chrono::Utc>>,
    /// delayed 状态的到期时间（1308 用量上限重置点 + 缓冲）；其余状态 NULL。
    /// 021 迁移引入——旧代码 SELECT * 对多余列无感。部署序铁律（M-5，2026-12-03 评审）：
    /// **先 `sqlx migrate run` 再重启 src-server**——次序颠倒时新二进制所有 SELECT 读
    /// 路径 500 而 enqueue（RETURNING id）反成功 =「入队成功永远查不到」混合态。
    pub run_at: Option<chrono::DateTime<chrono::Utc>>,
    pub retry_count: i32,
    pub max_retries: i32,
    pub cancel_requested: bool,
    pub item_states: serde_json::Value,  // JSONB
    pub lease_expires_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// D 产出 → C 透传存 result JSONB + 发给 API 前端。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct IngestJobResult {
    pub new_pages: Vec<String>,
    /// 多源累积合并页（只进此列表不进 new_pages，评审 A-M1）。
    #[serde(default)]
    pub merged_pages: Vec<String>,
    /// F-A 结构化分流：merge 膨胀页级记录（每项仅 path/merged_len/combined_len，
    /// 勿塞内容片段）。仅构造+序列化透传，src-server 内从不反序列化。
    #[serde(default)]
    pub merge_stats: Vec<serde_json::Value>,
    /// G1 源级计账：dedup 跳过（ingested_files 同 hash）的 source_path 清单。
    /// resume 快路径预期行为，不进 warnings；仅构造+序列化透传。
    #[serde(default)]
    pub dedup_skipped: Vec<String>,
    /// G2 源级计账：processed 为 Some 但 pages 为空的源（每源另有 1 条 warning）。
    #[serde(default)]
    pub zero_page_sources: Vec<String>,
    pub updated_reserved: Vec<String>,
    pub warnings: Vec<String>,
}

/// ingest job 生命周期事件（SSE 推送给前端 + 内部观察）。
#[derive(Clone, serde::Serialize)]
pub struct JobEvent {
    pub job_id: Uuid,
    pub kind: &'static str,  // stage_changed|progress|item_done|item_failed|job_succeeded|job_failed|job_cancelled（示意，非穷举）
    pub payload: serde_json::Value,
}

/// 发事件到 broadcast channel（无接收端时 send 报错忽略——`let _ =`）。
pub fn emit_job_event(state: &AppState, job_id: Uuid, kind: &'static str, payload: serde_json::Value) {
    let _ = state.job_events.send(JobEvent { job_id, kind, payload });
}

/// API 返回给前端的精简视图。
#[derive(Debug, serde::Serialize)]
pub struct JobResponse {
    pub id: String,
    pub project_id: i32,
    pub status: String,
    pub stage: Option<String>,
    pub progress: i32,
    pub error: Option<String>,
    pub result: Option<serde_json::Value>,
    pub created_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    /// delayed 状态的到期时间（rfc3339）；其余状态 null。前端据此显示重置时刻。
    pub run_at: Option<String>,
    pub retry_count: i32,
    pub cancel_requested: bool,
    pub item_states: serde_json::Value,
}

// ── 映射 helper ──

fn job_to_response(job: IngestJob) -> JobResponse {
    JobResponse {
        id: job.id.to_string(),
        project_id: job.project_id,
        status: job.status,
        stage: job.stage,
        progress: job.progress,
        error: job.error,
        result: job.result,
        created_at: job.created_at.to_rfc3339(),
        started_at: job.started_at.map(|t| t.to_rfc3339()),
        finished_at: job.finished_at.map(|t| t.to_rfc3339()),
        run_at: job.run_at.map(|t| t.to_rfc3339()),
        retry_count: job.retry_count,
        cancel_requested: job.cancel_requested,
        item_states: job.item_states,
    }
}

// ── 入队 ──

/// ① PG INSERT（真相源）→ 成功 → LPUSH redis 队列。
/// LPUSH 失败不返 Err——recover_pending 下次启动/恢复重投。
pub async fn enqueue(
    state: &AppState,
    project_id: i32,
    user_id: i32,
    source_paths: Vec<String>,
) -> Result<Uuid, AppError> {
    let row = sqlx::query(
        "INSERT INTO ingest_jobs (project_id, created_by, source_paths) \
         VALUES ($1, $2, $3::text[]) RETURNING id"
    )
    .bind(project_id)
    .bind(user_id)
    .bind(&source_paths)
    .fetch_one(&state.db)
    .await
    .map_err(AppError::from)?;

    let job_id: Uuid = row.get("id");

    // LPUSH——失败不致命。job 在 PG 里，recover_pending 补偿。
    // redis get 失败 fall through（不返 Err）；LPUSH 失败 warn 不致命。
    match state.redis.get().await {
        Ok(mut redis) => {
            // LPUSH 返回 list 长度（i64），我们不关心该值。
            let _: i64 = redis::cmd("LPUSH")
                .arg("ingest:queue")
                .arg(job_id.to_string())
                .query_async(&mut *redis)
                .await
                .unwrap_or_else(|e| {
                    tracing::warn!(
                        "LPUSH failed for {}: {}——recover_pending will retry on restart",
                        job_id, e
                    );
                    0
                });
        }
        Err(e) => {
            tracing::warn!(
                "enqueue redis get for {}: {}——job in PG, recover_pending will retry on restart",
                job_id, e
            );
        }
    }
    Ok(job_id)
}

// ── 进度查询 ──

pub async fn job_status(state: &AppState, job_id: Uuid) -> Result<JobResponse, AppError> {
    let job: IngestJob = sqlx::query_as::<_, IngestJob>(
        "SELECT * FROM ingest_jobs WHERE id = $1"
    )
    .bind(job_id)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| AppError::ResourceNotFound("ingest job not found".into()))?;
    Ok(job_to_response(job))
}

pub async fn list_jobs(
    state: &AppState,
    project_id: i32,
    status_filter: Option<&str>,
    limit: Option<i64>,
) -> Result<Vec<JobResponse>, AppError> {
    let limit = limit.unwrap_or(20).min(100);
    let jobs: Vec<IngestJob> = if let Some(status) = status_filter {
        sqlx::query_as::<_, IngestJob>(
            "SELECT * FROM ingest_jobs WHERE project_id = $1 AND status = $2 \
             ORDER BY created_at DESC LIMIT $3"
        )
        .bind(project_id).bind(status).bind(limit)
        .fetch_all(&state.db).await?
    } else {
        sqlx::query_as::<_, IngestJob>(
            "SELECT * FROM ingest_jobs WHERE project_id = $1 \
             ORDER BY created_at DESC LIMIT $2"
        )
        .bind(project_id).bind(limit)
        .fetch_all(&state.db).await?
    };
    Ok(jobs.into_iter().map(job_to_response).collect())
}

// ── 进度更新（worker / D 用）──

pub async fn update_job_stage(
    state: &AppState,
    job_id: Uuid,
    stage: &str,
    progress: i32,
) -> Result<(), AppError> {
    sqlx::query("UPDATE ingest_jobs SET stage=$1, progress=$2 WHERE id=$3")
        .bind(stage).bind(progress).bind(job_id)
        .execute(&state.db).await?;
    // #2 修正（code-review）：发 stage_changed 事件，让 SSE 客户端看到进度推进（spec §8.2）。
    emit_job_event(
        state,
        job_id,
        "stage_changed",
        serde_json::json!({ "stage": stage, "progress": progress }),
    );
    Ok(())
}

/// 条件认领：pending→running（+started_at），带 status 守卫并返回 rows_affected。
/// worker 侧 0 行即跳过——双消费者 + recover 重复入队（重启叠副本）时，同一 job
/// 只会被一个消费者真跑，重复弹出/陈旧已终态副本都降级为 no-op（worker-concurrency
/// 评审 I-1；先例=manual_retry 的条件 UPDATE+rows_affected）。
pub async fn mark_job_running(state: &AppState, job_id: Uuid) -> Result<u64, AppError> {
    let affected = sqlx::query(
        "UPDATE ingest_jobs SET status='running', started_at=NOW() WHERE id=$1 AND status='pending'",
    )
    .bind(job_id)
    .execute(&state.db)
    .await?
    .rows_affected();
    if affected > 0 {
        emit_job_event(state, job_id, "job_running", serde_json::json!({}));
    }
    Ok(affected)
}

pub async fn mark_job_failed(
    state: &AppState,
    job_id: Uuid,
    error: &str,
) -> Result<(), AppError> {
    sqlx::query("UPDATE ingest_jobs SET status='failed', error=$1, finished_at=NOW() WHERE id=$2")
        .bind(error).bind(job_id)
        .execute(&state.db).await?;
    emit_job_event(state, job_id, "job_failed", serde_json::json!({}));
    Ok(())
}

pub async fn mark_job_succeeded(
    state: &AppState,
    job_id: Uuid,
    result: &IngestJobResult,
) -> Result<(), AppError> {
    let result_json = serde_json::to_value(result)
        .map_err(|e| AppError::InternalError(format!("serialize result: {}", e)))?;
    sqlx::query("UPDATE ingest_jobs SET status='succeeded', result=$1, progress=100, finished_at=NOW() WHERE id=$2")
        .bind(&result_json).bind(job_id)
        .execute(&state.db).await?;
    emit_job_event(state, job_id, "job_succeeded", serde_json::json!({}));
    Ok(())
}

// ── 取消（cancel_requested 协作式）──

/// 请求取消（endpoint 调）：仅置 cancel_requested=TRUE。worker 在下个 checkpoint 响应。
pub async fn request_cancel(state: &AppState, job_id: Uuid) -> Result<(), AppError> {
    sqlx::query("UPDATE ingest_jobs SET cancel_requested=TRUE WHERE id=$1")
        .bind(job_id).execute(&state.db).await?;
    Ok(())
}

/// 标记 cancelled（pipeline check_cancel 命中时调）。
/// run_at 一并清（M-2②，2026-12-03 评审）：running 态 job 本不该有 run_at，兜底清掉
/// 防止任何路径把 cancelled 行留在「终态 + 非空 run_at」的矛盾形态（tick 取消臂同口径）。
pub async fn mark_job_cancelled(state: &AppState, job_id: Uuid) -> Result<(), AppError> {
    sqlx::query(
        "UPDATE ingest_jobs SET status='cancelled', finished_at=NOW(), run_at=NULL WHERE id=$1",
    )
    .bind(job_id).execute(&state.db).await?;
    emit_job_event(state, job_id, "job_cancelled", serde_json::json!({}));
    Ok(())
}

/// 检查取消：cancel_requested=true → mark_cancelled + Err(Cancelled)；否则 Ok。
pub async fn check_cancel(state: &AppState, job_id: Uuid) -> Result<(), AppError> {
    let cancel: bool = sqlx::query_scalar("SELECT cancel_requested FROM ingest_jobs WHERE id=$1")
        .bind(job_id).fetch_optional(&state.db).await?.unwrap_or(false);
    if cancel {
        mark_job_cancelled(state, job_id).await?;
        return Err(AppError::Cancelled);
    }
    Ok(())
}

/// ① 领任务检查点（只读，spec §1/B-3）：cancel_requested=true → Ok(true)。
/// 与 check_cancel 的区别：不 mark_job_cancelled、不发事件——并发领任务的
/// N 路各自 peek 零副作用；唯一的 mark 由归并段收到 Cancelled 变体时执行
/// （每 job 恰一次、job_cancelled 事件恰一条）。
pub async fn peek_cancel(state: &AppState, job_id: Uuid) -> Result<bool, AppError> {
    let cancel: bool = sqlx::query_scalar("SELECT cancel_requested FROM ingest_jobs WHERE id=$1")
        .bind(job_id)
        .fetch_optional(&state.db)
        .await?
        .unwrap_or(false);
    Ok(cancel)
}

// ── 重试 ──

/// 自动重试：status=pending, retry_count++（worker 在调此函数前已 sleep backoff）。不校验当前 status。重投 Redis。
/// 清 finished_at/progress/stage——避免重投 job 携带矛盾状态（finished_at 非 NULL / progress=100）。
pub async fn mark_job_retry_pending(state: &AppState, job_id: Uuid, error: &str) -> Result<(), AppError> {
    sqlx::query("UPDATE ingest_jobs SET status='pending', retry_count=retry_count+1, error=$2, finished_at=NULL, progress=0, stage=NULL WHERE id=$1")
        .bind(job_id).bind(error).execute(&state.db).await?;
    emit_job_event(state, job_id, "job_retry", serde_json::json!({}));
    // 重投 Redis（复用 enqueue 的 LPUSH；enqueue 还做 INSERT——这里只 LPUSH）
    if let Ok(mut redis) = state.redis.get().await {
        let _: i64 = redis::cmd("LPUSH").arg("ingest:queue").arg(job_id.to_string())
            .query_async(&mut *redis).await.unwrap_or(0);
    }
    Ok(())
}

// ── 1308 用量上限延迟重投（delayed 状态，021 迁移）──

/// worker 命中带重置点的限流错误（1308）时调用：status→delayed，run_at=重置点+缓冲。
/// **不动 retry_count**——延迟重投不耗重试预算（5h 窗耗尽不是 job 自身的错；预算
/// 耗尽把它打成 failed 只会制造人工重提负担，2026-12-02 实证）。条件守卫
/// status='running' 与 mark_job_running 同款：陈旧/竞态副本降级为 0 行 no-op。
pub async fn mark_job_delayed(
    state: &AppState,
    job_id: Uuid,
    run_at: chrono::DateTime<chrono::Utc>,
    error: &str,
) -> Result<u64, AppError> {
    let affected = sqlx::query(
        "UPDATE ingest_jobs SET status='delayed', run_at=$2, error=$3 WHERE id=$1 AND status='running'",
    )
    .bind(job_id).bind(run_at).bind(error)
    .execute(&state.db).await?
    .rows_affected();
    if affected > 0 {
        emit_job_event(state, job_id, "job_delayed", serde_json::json!({ "run_at": run_at.to_rfc3339() }));
    }
    Ok(affected)
}

/// 30s 调度 tick / recover_pending 共用：扫 run_at 到期的 delayed job 结算。
/// cancel_requested 已置的（等待期用户反悔）直接终态——**不等 run_at**（C-2，2026-12-03
/// 评审：固定 5h 窗下反悔最长被拖满整个等待期才结算）；取消臂条件 UPDATE（M-2①）：
/// SELECT→UPDATE 窗口内 manual_retry 重投的 job 降级 no-op，不被改写成 cancelled。
/// 其余回 pending、清 run_at、LPUSH 重投（UPDATE→LPUSH 次序与 mark_job_retry_pending
/// 一致，LPUSH 失败由重启 recover 兜底）。未到期且未取消的 delayed 原地不动。
/// **error 列有意不清**（评审 M-2③ 的取舍）：残留旧 marker 是 handle_job_error 过期臂
/// 递增退避（C-1）的记忆源，清掉即抹掉「上一轮等了多久」的信号。
pub async fn requeue_due_delayed(
    state: &AppState,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<usize, AppError> {
    let due: Vec<(Uuid, bool)> = sqlx::query_as(
        "SELECT id, cancel_requested FROM ingest_jobs
         WHERE status='delayed' AND (run_at <= $1 OR cancel_requested)",
    )
    .bind(now)
    .fetch_all(&state.db)
    .await?;
    let mut requeued = 0;
    for (id, cancel_requested) in due {
        if cancel_requested {
            // 条件守卫 + 清 run_at（M-2①②）：与重投臂对称的降级 no-op，终态不留
            // 非 NULL run_at 残留。
            let affected = sqlx::query(
                "UPDATE ingest_jobs SET status='cancelled', finished_at=NOW(), run_at=NULL
                 WHERE id=$1 AND status='delayed'",
            )
            .bind(id)
            .execute(&state.db).await?
            .rows_affected();
            if affected > 0 {
                emit_job_event(state, id, "job_cancelled", serde_json::json!({}));
            }
            continue;
        }
        // 条件守卫：并发改走（manual_retry/下个 tick 叠副本）降级为 no-op
        let affected = sqlx::query(
            "UPDATE ingest_jobs SET status='pending', run_at=NULL WHERE id=$1 AND status='delayed'",
        )
        .bind(id)
        .execute(&state.db).await?
        .rows_affected();
        if affected == 0 {
            continue;
        }
        emit_job_event(state, id, "job_retry", serde_json::json!({}));
        if let Ok(mut redis) = state.redis.get().await {
            let _: i64 = redis::cmd("LPUSH").arg("ingest:queue").arg(id.to_string())
                .query_async(&mut *redis).await.unwrap_or(0);
        }
        requeued += 1;
    }
    Ok(requeued)
}

/// 手动重试（endpoint 调）：校验 status∈{failed,cancelled,delayed}，retry_count **重置 0**（重新发放自动重试额度），重投。
/// 清 finished_at/progress/stage/error/run_at——failed/cancelled job 的 finished_at 已设、
/// progress 多为 100，delayed 的 run_at 已设，须一并清（delayed 手动救 = 立即重投不等重置点）。
pub async fn manual_retry(state: &AppState, job_id: Uuid) -> Result<(), AppError> {
    let affected = sqlx::query(
        "UPDATE ingest_jobs
         SET status='pending', retry_count=0, error=NULL, cancel_requested=FALSE, run_at=NULL,
             finished_at=NULL, progress=0, stage=NULL
         WHERE id=$1 AND status IN ('failed','cancelled','delayed')",
    ).bind(job_id).execute(&state.db).await?.rows_affected();
    if affected == 0 {
        return Err(AppError::BadRequest("job not in failed/cancelled/delayed state".into()));
    }
    emit_job_event(state, job_id, "job_retry", serde_json::json!({}));
    if let Ok(mut redis) = state.redis.get().await {
        let _: i64 = redis::cmd("LPUSH").arg("ingest:queue").arg(job_id.to_string())
            .query_async(&mut *redis).await.unwrap_or(0);
    }
    Ok(())
}

// ── 三态标记 + item_state ──

/// 三态之一：部分 source failed 但有成功 → succeeded_with_warnings。
pub async fn mark_job_succeeded_with_warnings(state: &AppState, job_id: Uuid, result: &IngestJobResult) -> Result<(), AppError> {
    sqlx::query("UPDATE ingest_jobs SET status='succeeded_with_warnings', progress=100, result=$2, finished_at=NOW() WHERE id=$1")
        .bind(job_id).bind(serde_json::to_value(result).unwrap_or(serde_json::Value::Null))
        .execute(&state.db).await?;
    emit_job_event(state, job_id, "job_succeeded_with_warnings", serde_json::json!({}));
    Ok(())
}

/// 更新某 source 的 item_state（done/failed/skipped + error）。item_states 是 JSONB 数组。
pub async fn update_item_state(state: &AppState, job_id: Uuid, path: &str, item_status: &str, error: Option<&str>) -> Result<(), AppError> {
    // 读当前 item_states，upsert 该 path，写回
    let cur: serde_json::Value = sqlx::query_scalar("SELECT item_states FROM ingest_jobs WHERE id=$1")
        .bind(job_id).fetch_one(&state.db).await?;
    let mut arr = cur.as_array().cloned().unwrap_or_default();
    let entry = serde_json::json!({ "path": path, "status": item_status, "error": error });
    if let Some(slot) = arr.iter_mut().find(|v| v.get("path").and_then(|p| p.as_str()) == Some(path)) {
        *slot = entry;
    } else {
        arr.push(entry);
    }
    sqlx::query("UPDATE ingest_jobs SET item_states=$2 WHERE id=$1")
        .bind(job_id).bind(serde_json::Value::Array(arr)).execute(&state.db).await?;
    let kind = if item_status == "done" { "item_done" } else { "item_failed" };
    emit_job_event(state, job_id, kind, serde_json::json!({ "path": path, "status": item_status }));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{next_status, is_transient_job_err, job_retry_delay};
    use crate::AppError;

    #[test]
    fn next_status_legal_transitions() {
        assert_eq!(next_status("pending", "claim"), Some("running"));
        assert_eq!(next_status("running", "succeeded_clean"), Some("succeeded"));
        assert_eq!(next_status("running", "succeeded_with_warnings"), Some("succeeded_with_warnings"));
        assert_eq!(next_status("running", "cancel"), Some("cancelled"));
        assert_eq!(next_status("running", "transient_retry"), Some("pending"));
        assert_eq!(next_status("running", "fail"), Some("failed"));
        assert_eq!(next_status("failed", "manual_retry"), Some("pending"));
        assert_eq!(next_status("cancelled", "manual_retry"), Some("pending"));
        // 1308 延迟重投三臂
        assert_eq!(next_status("running", "delay"), Some("delayed"));
        assert_eq!(next_status("delayed", "delay_elapsed"), Some("pending"));
        assert_eq!(next_status("delayed", "cancel"), Some("cancelled"));
        assert_eq!(next_status("delayed", "manual_retry"), Some("pending"));
    }

    #[test]
    fn next_status_illegal_rejected() {
        assert_eq!(next_status("succeeded", "claim"), None);
        assert_eq!(next_status("pending", "cancel"), None); // 未运行不可取消
        assert_eq!(next_status("failed", "transient_retry"), None); // 失败只走手动 retry
        assert_eq!(next_status("delayed", "claim"), None); // delayed 不在 Redis 队列，无 claim
        assert_eq!(next_status("delayed", "transient_retry"), None); // delayed 重投走 tick，不耗预算
    }

    #[test]
    fn is_transient_classification() {
        // sqlx 0.7 无 PoolClosed 变体；用 ColumnNotFound 作为可构造的 DatabaseError 来源
        assert!(is_transient_job_err(&AppError::DatabaseError(sqlx::Error::ColumnNotFound("x".into()))));
        assert!(is_transient_job_err(&AppError::IoError(std::io::Error::new(std::io::ErrorKind::TimedOut, "x"))));
        assert!(is_transient_job_err(&AppError::LlmApiError("embed HTTP 503: down".into())));
        assert!(is_transient_job_err(&AppError::LlmApiError("step1: API error 503: upstream down".into())));
        assert!(is_transient_job_err(&AppError::LlmApiError("connect timeout".into())));
        assert!(is_transient_job_err(&AppError::InternalError("redis SET: connection refused".into())));
        // 非瞬态
        assert!(!is_transient_job_err(&AppError::BadRequest("bad".into())));
        assert!(!is_transient_job_err(&AppError::ResourceNotFound("x".into())));
        assert!(!is_transient_job_err(&AppError::InternalError("DOCX parse error: bad format".into())));
        assert!(!is_transient_job_err(&AppError::LlmApiError("HTTP 400 content violation".into())));
        assert!(!is_transient_job_err(&AppError::Cancelled));

        // —— r1 G-1：429/限流归入瞬态。承重链：批量 429 → 单源 Failed → warnings →
        // all-failed InternalError，消息含 "Rate limited"（429 在 llm_stream.rs:207
        // 前置映射为 RateLimited，Display "Rate limited"，不会以 "API error 429"
        // 形态出现——"rate limit" 模式承重，不可精简掉）。
        assert!(is_transient_job_err(&AppError::LlmApiError("step1: Rate limited".into())));
        assert!(is_transient_job_err(&AppError::LlmApiError("embed HTTP 429: quota".into())));
        assert!(is_transient_job_err(&AppError::InternalError(
            "all 3 source(s) failed: process raw/a.md: step1: Rate limited".into()
        )));
        // 非瞬态面不受影响
        assert!(!is_transient_job_err(&AppError::LlmApiError("HTTP 400 content violation".into())));
    }

    #[test]
    fn rate_limited_job_err_backs_off_minute_scale() {
        use std::time::Duration;
        // all-failed 承重文本（429 前置映射 RateLimited，经 warnings join 以 InternalError 到达 worker）
        let e = AppError::InternalError(
            "Internal error: all 1 source(s) failed: process sources/clips/x.md: LLM API error: step1: Rate limited".into(),
        );
        assert_eq!(job_retry_delay(&e, 0), Duration::from_secs(30));
        assert_eq!(job_retry_delay(&e, 1), Duration::from_secs(120));
        assert_eq!(job_retry_delay(&e, 2), Duration::from_secs(300));
        // 超出档位（max_retries 调大后）封顶末档，不 panic
        assert_eq!(job_retry_delay(&e, 9), Duration::from_secs(300));
        // LlmApiError 直传形态同款分档
        assert_eq!(job_retry_delay(&AppError::LlmApiError("embed HTTP 429: busy".into()), 0), Duration::from_secs(30));
    }

    #[test]
    fn other_transient_job_err_keeps_fast_backoff() {
        use std::time::Duration;
        // 连接被拒等快速失败瞬态沿用 embedding::backoff_delay 1s/2s/4s（spec queue-reliability §6.2）
        let e = AppError::IoError(std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "x"));
        assert_eq!(job_retry_delay(&e, 0), Duration::from_secs(1));
        assert_eq!(job_retry_delay(&e, 1), Duration::from_secs(2));
        assert_eq!(job_retry_delay(&e, 2), Duration::from_secs(4));
        let e = AppError::LlmApiError("step1: API error 503: upstream down".into());
        assert_eq!(job_retry_delay(&e, 2), Duration::from_secs(4));
    }
}
