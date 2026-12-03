// services/ingest_worker.rs
// ingest worker 调度层——redis 触发队列消费 + 同进程 tokio task + 重启恢复。
// D (ingest_pipeline) 已就绪：worker_loop 取到 job → run_ingest_job → 按结果标记 succeeded/failed。

use uuid::Uuid;
use crate::{AppError, AppState};
use crate::services::ingest_queue::IngestJob;

/// job 级消费者数收敛 1..=8（镜像 ingest_pipeline::clamp_source_concurrency；
/// config 侧只存原始值，消费点读取时统一过本函数，集成测试直接改
/// state.config.ingest.worker_concurrency 后无需自行 clamp）。
fn clamp_worker_concurrency(n: usize) -> usize {
    n.clamp(1, 8)
}

/// 30s 周期扫描 delayed 到期 job 重投（1308 用量上限延迟重投的调度侧；
/// token_cleanup 同款 spawn+循环模式）。delayed job 不占 Redis 队列、worker 不 sleep
/// 空占消费者，到期由本 tick（或重启 recover_pending）捡起。
pub fn spawn_delayed_requeue(state: AppState) {
    tokio::spawn(async move {
        tracing::info!("ingest delayed-requeue scheduler started (30s tick)");
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            match crate::services::ingest_queue::requeue_due_delayed(&state, chrono::Utc::now()).await {
                Ok(n) if n > 0 => tracing::info!("requeue: {} delayed ingest job(s) 到期重投", n),
                Ok(_) => {}
                Err(e) => tracing::error!("requeue_due_delayed error: {}", e),
            }
        }
    });
}

/// server 启动时调用一次：recover_pending 后 spawn N 个 worker_loop 竞争消费。
pub fn spawn_worker(state: AppState) {
    tokio::spawn(async move {
        tracing::info!("ingest worker started");

        match recover_pending(&state).await {
            Ok(n) if n > 0 => tracing::info!("recovered {} pending ingest jobs", n),
            Ok(_) => {}
            Err(e) => tracing::error!("recover_pending error: {}", e),
        }

        // recover 必须先于消费者起跑：消费者会把领取到的 job 标成 running，若 recover
        // 晚于消费者，会把在飞 job 当 stale 再投回队列——N≥2 时重复副本可能被第二个
        // 消费者并发弹出双跑。N 个消费者竞争 BRPOP 天然各领各的 job（job 级并发 =
        // worker_concurrency，上界 1..=8 镜像 source 级 clamp——BRPOP 阻塞任务各占一条
        // 共享池连接，无界 env 手滑会饿死同池 research worker，评审 I-2）。
        let consumers = clamp_worker_concurrency(state.config.ingest.worker_concurrency);
        tracing::info!("ingest worker consumers: {}", consumers);
        for _ in 0..consumers {
            let st = state.clone();
            tokio::spawn(worker_loop(st));
        }
    });
}

async fn worker_loop(state: AppState) {
    loop {
        // BRPOP 阻塞等待（0 = 无限超时）；返回 (key, value) tuple
        let (queue_key, job_id_str): (String, String) = {
            let mut redis = match state.redis.get().await {
                Ok(c) => c,
                Err(e) => {
                    tracing::error!("redis get in worker: {}——retry in 5s", e);
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    continue;
                }
            };
            match redis::cmd("BRPOP")
                .arg("ingest:queue")
                .arg("0")
                .query_async(&mut *redis)
                .await
            {
                Ok(val) => val,
                Err(e) => {
                    tracing::error!("BRPOP error: {}——retry in 2s", e);
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    continue;
                }
            }
        };
        let _ = queue_key; // BRPOP key，已确认是 "ingest:queue"

        let job_id: Uuid = match job_id_str.parse() {
            Ok(id) => id,
            Err(e) => {
                tracing::warn!("invalid job_id in queue: {}——skipping: {}", job_id_str, e);
                continue;
            }
        };

        // 从 PG 取完整 job 详情
        let job: IngestJob = match sqlx::query_as::<_, IngestJob>(
            "SELECT * FROM ingest_jobs WHERE id = $1"
        )
        .bind(job_id)
        .fetch_optional(&state.db)
        .await
        {
            Ok(Some(j)) => j,
            Ok(None) => {
                tracing::warn!("job {} not found in PG——stale queue entry", job_id);
                continue;
            }
            Err(e) => {
                tracing::error!("fetch job {}: {}", job_id, e);
                continue;
            }
        };

        // 条件认领（I-1）：0 行 = recover 叠加的重复队列副本或已终态陈旧副本——跳过
        // 不跑，同 job 永远只被一个消费者真执行。认领查询出错同样跳过：DB 不健康时
        // run_ingest_job 也活不成，pending 行留待下次重启 recover_pending 重投。
        match crate::services::ingest_queue::mark_job_running(&state, job_id).await {
            Ok(1) => {}
            Ok(n) => {
                tracing::warn!("job {} claim skipped (rows_affected={}): 重复队列副本或已终态", job_id, n);
                continue;
            }
            Err(e) => {
                tracing::error!("claim job {}: {}——skip, 留待 recover", job_id, e);
                continue;
            }
        }

        // D (ingest_pipeline) 已就绪：执行 job，按结果标记 succeeded/failed。
        match crate::services::ingest_pipeline::run_ingest_job(&state, &job).await {
            Ok(result) => {
                tracing::info!(
                    "job {} done: {} new pages, {} merged pages, {} reserved, {} warnings",
                    job_id,
                    result.new_pages.len(),
                    result.merged_pages.len(),
                    result.updated_reserved.len(),
                    result.warnings.len()
                );
                if result.warnings.is_empty() {
                    let _ = crate::services::ingest_queue::mark_job_succeeded(&state, job_id, &result)
                        .await;
                } else {
                    let _ = crate::services::ingest_queue::mark_job_succeeded_with_warnings(&state, job_id, &result)
                        .await;
                }
            }
            Err(AppError::Cancelled) => {
                // pipeline check_cancel 已 mark_job_cancelled；此处仅记日志，不重试、不 mark_failed
                tracing::info!("job {} cancelled at checkpoint", job_id);
            }
            Err(e) => {
                handle_job_error(&state, &job, &e).await;
            }
        }
    }
}

/// job 失败分派（自 worker_loop 抽出以便集成测试直调——不需要真 LLM/BRPOP）。
/// 优先级：
/// ① 带重置点的限流（1308）→ mark_job_delayed：不 sleep（消费者立即释放）、
///    不入队（Redis 零占用）、**不耗重试预算**——marker 由 llm_stream::reset_marker
///    写入 Display，经 step1 前缀 + warnings join 后仍在，parse_reset_point 反解。
///    marker 只在限流类错误上解析（is_rate_limited_job_err 先行，M-1）；重置点已
///    过期走递增退避（30s 起步翻倍至 15min 封顶，C-1，记忆源 = error 列残留旧 marker）。
/// ② 无重置点的瞬态（1302/突发 429/连接错）且预算内 → 退避 sleep 后重投（耗预算）。
/// ③ 其余 → failed。
pub async fn handle_job_error(state: &AppState, job: &IngestJob, e: &AppError) {
    let job_id = job.id;
    // marker 解析先过限流类判定（M-1，2026-12-03 评审）：marker 形态「(resets at …)」
    // 当前唯一产生方是 llm_stream::reset_marker（只挂 RateLimited），parse 本身是纯
    // 文本反解——先验限流类钉死「未来某非限流错误文本天然含该形态」的误分派面。
    let reset = if crate::services::ingest_queue::is_rate_limited_job_err(e) {
        crate::services::llm_stream::parse_reset_point(&e.to_string())
    } else {
        None
    };
    if let Some(reset) = reset {
        const MAX_RESET_DELAY_SECS: i64 = 5 * 3600 + 31 * 60;
        let now = chrono::Utc::now();
        let computed = reset + chrono::Duration::seconds(60);
        if computed > now {
            // 合理性钳制：重置点在未来且距 now 不超过 5h30m+60s——zai 是 5h 窗，更远 =
            // 报文/时区假设失效，弃用 warn 后落退避分档（不 return，落 ②/③）。
            if (computed - now).num_seconds() <= MAX_RESET_DELAY_SECS {
                tracing::warn!(
                    "job {} rate limited until {}——delayed，重试预算不动（1308 用量上限）",
                    job_id,
                    computed.to_rfc3339()
                );
                if let Err(err) = crate::services::ingest_queue::mark_job_delayed(
                    state,
                    job_id,
                    computed,
                    &e.to_string(),
                )
                .await
                {
                    // C-4（2026-12-03 评审）：吞错会让 job 留 running（Redis 无副本），
                    // 只能等重启 recover——至少留痕可见。
                    tracing::error!(
                        "job {} mark_job_delayed 失败（留 running 待重启 recover）: {}",
                        job_id,
                        err
                    );
                }
                return;
            }
            tracing::warn!(
                "job {} reset point {} 超合理性上限(5h31m)——弃用，落退避分档",
                job_id,
                computed.to_rfc3339()
            );
        } else {
            // 过期臂：重置点已过去（陈旧报文/时钟偏斜/provider 上一窗残留）。固定 30s
            // 在「报文恒过期」场景会形成 30s 节拍热循环（C-1，2026-12-03 评审：每圈一次
            // 429 + job_delayed/job_retry 事件对 + 两行日志，可持续整个真实窗口）——
            // 递增退避：上次延迟的记忆取 error 列残留旧 marker（重投不清 error 是有意
            // 设计，见 requeue_due_delayed 注释），prev_run_at = 旧重置点+60s，
            // delay = clamp(2×(now−prev_run_at), 30s, 15min)：30s→60s→…→15min 封顶。
            let prev_run_at = job
                .error
                .as_deref()
                .and_then(crate::services::llm_stream::parse_reset_point)
                .map(|r| r + chrono::Duration::seconds(60))
                .filter(|prev| *prev <= now);
            let delay_secs = prev_run_at
                .map(|prev| ((now - prev).num_seconds() * 2).clamp(30, 15 * 60))
                .unwrap_or(30);
            let run_at = now + chrono::Duration::seconds(delay_secs);
            tracing::warn!(
                "job {} 重置点 {} 已过期——delayed {}s 后重投（递增退避），重试预算不动（1308 用量上限）",
                job_id,
                reset.to_rfc3339(),
                delay_secs
            );
            if let Err(err) = crate::services::ingest_queue::mark_job_delayed(
                state,
                job_id,
                run_at,
                &e.to_string(),
            )
            .await
            {
                tracing::error!(
                    "job {} mark_job_delayed 失败（留 running 待重启 recover）: {}",
                    job_id,
                    err
                );
            }
            return;
        }
    }
    let transient = crate::services::ingest_queue::is_transient_job_err(e);
    let under_budget = job.retry_count < job.max_retries;
    if transient && under_budget {
        // 限流与其余瞬态分档退避（ingest_queue::job_retry_delay：秒级三连对 429 必然再撞）
        let delay = crate::services::ingest_queue::job_retry_delay(e, job.retry_count as u32);
        tracing::warn!(
            "job {} transient err (attempt {}/{}): {}——retry after backoff {:?}",
            job_id, job.retry_count, job.max_retries, e, delay
        );
        tokio::time::sleep(delay).await;
        let _ = crate::services::ingest_queue::mark_job_retry_pending(state, job_id, &e.to_string())
            .await;
    } else {
        tracing::error!("job {} failed: {}", job_id, e);
        let _ = crate::services::ingest_queue::mark_job_failed(state, job_id, &e.to_string())
            .await;
    }
}

/// 启动时扫描 PG 中未完成的 job（pending + running）→ 重新 LPUSH 到队列。
/// "running" 的 job 是上次崩溃/重启前正在处理的——pipeline 内缓存+幂等 upsert 保证重投安全。
/// LPUSH 前须先 running→pending 重置：条件认领守卫（mark_job_running 只认 pending）下，
/// 未重置的 running 副本弹出必得 0 行跳过——job 永卡 running（manual_retry 只救
/// failed/cancelled），唯一出路=直接改库（commits-review-20261012 Critical）。
/// 本函数在消费者 spawn 前跑完（spawn_worker :21-36 顺序），重置与认领无竞态；
/// 守卫不放宽到两态——那会重开并发双跑洞。
/// delayed 善后（1308 延迟重投）：只捡 run_at 到期的回队，**未到期原地不动**——
/// 重启不能把还没到重置点的 job 提前放行。放在 pending LPUSH 之后：requeue_due_delayed
/// 自带 LPUSH，先翻后取会让上面的全量扫描把同一 job 双重入队。
/// 【多进程边记档（复审 Minor）】全仓无单实例锁且 spawn_worker 先于 TcpListener::bind
/// （main.rs :26/:35）——手滑起的第二实例会在 bind 失败死亡前跑本函数，把第一实例
/// 在飞 job 重置+重投＝跨进程双跑。触发需运维错误，launchd 单 label 兜底，接受现状。
pub async fn recover_pending(state: &AppState) -> Result<usize, AppError> {
    let reset = sqlx::query("UPDATE ingest_jobs SET status='pending' WHERE status='running'")
        .execute(&state.db)
        .await?
        .rows_affected();
    if reset > 0 {
        tracing::info!("recover: {} running job(s) → pending（崩溃/重启残留）", reset);
    }
    let pending: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM ingest_jobs WHERE status IN ('pending', 'running')"
    )
    .fetch_all(&state.db)
    .await?;

    if !pending.is_empty() {
        let mut redis = state.redis.get().await.map_err(AppError::from)?;
        for id in &pending {
            let _: i64 = redis::cmd("LPUSH")
                .arg("ingest:queue")
                .arg(id.to_string())
                .query_async(&mut *redis)
                .await
                .unwrap_or_else(|e| {
                    tracing::error!("recover_pending LPUSH {}: {}", id, e);
                    0
                });
        }
    }

    let due = crate::services::ingest_queue::requeue_due_delayed(state, chrono::Utc::now()).await?;
    Ok(pending.len() + due)
}

#[cfg(test)]
mod tests {
    use super::clamp_worker_concurrency;

    #[test]
    fn clamp_worker_concurrency_bounds() {
        assert_eq!(clamp_worker_concurrency(0), 1);
        assert_eq!(clamp_worker_concurrency(1), 1);
        assert_eq!(clamp_worker_concurrency(2), 2);
        assert_eq!(clamp_worker_concurrency(8), 8);
        assert_eq!(clamp_worker_concurrency(9), 8);
        assert_eq!(clamp_worker_concurrency(usize::MAX), 8);
    }
}
