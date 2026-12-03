// Phase 3 队列可靠性集成测：取消 + 手动重试重置。
// 需 PG(docker @5433) + Redis(@6380)。#[ignore] → 显式 `cargo test --test integration ingest_reliability_test -- --ignored`。
// 照 ingest_queue_test 的自播种 setup（register→team→project via API），不依赖固定 project id。
use llm_wiki_server::services::ingest_queue;
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// 复用 ingest_queue_test 的成熟 setup 模式（唯一 username/project，避免 DB 残留 + 并发冲突）。
async fn setup() -> (axum_test::TestServer, llm_wiki_server::AppState, i32, String) {
    let (app, state) = crate::setup_test_app().await;
    let server = axum_test::TestServer::new(app).unwrap();
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let username = format!("rtest_{}_{}", std::process::id(), n);
    let token = crate::register_user(
        &server,
        &username,
        &format!("{}@t.com", username),
        "password123",
    )
    .await;
    let team_id: i32 = sqlx::query_scalar(
        "SELECT id FROM teams WHERE created_by = (SELECT id FROM users WHERE username = $1)",
    )
    .bind(&username)
    .fetch_one(&state.db)
    .await
    .unwrap();
    let resp = server
        .post("/api/v1/projects")
        .add_header("authorization", format!("Bearer {}", token))
        .json(&serde_json::json!({"name": format!("rproj-{}", std::process::id()), "team_id": team_id}))
        .await;
    assert_eq!(resp.status_code(), axum::http::StatusCode::CREATED);
    let pid = resp.json::<serde_json::Value>()["id"].as_i64().unwrap() as i32;
    (server, state, pid, token)
}

/// 取消：request_cancel → check_cancel 命中 → mark_cancelled + Err(Cancelled)；status=cancelled。
#[tokio::test]
#[ignore = "requires PG + Redis"]
async fn cancel_marks_cancelled_and_leaves_writes() {
    let (_server, state, pid, token) = setup().await;
    let claims = llm_wiki_server::utils::verify_token(
        &format!("Bearer {}", token),
        state.config.jwt_secret(),
    )
    .unwrap();
    let uid: i32 = claims.sub.parse().unwrap();

    let job_id = ingest_queue::enqueue(&state, pid, uid, vec!["raw/cancel_probe.md".into()])
        .await
        .unwrap();

    // 请求取消（仅置 cancel_requested=TRUE）
    ingest_queue::request_cancel(&state, job_id).await.unwrap();

    // check_cancel 应 mark_cancelled 并返 Err(Cancelled)
    let err = ingest_queue::check_cancel(&state, job_id).await.unwrap_err();
    assert!(
        matches!(err, llm_wiki_server::AppError::Cancelled),
        "应返 AppError::Cancelled，got {:?}",
        err
    );

    let status: String = sqlx::query_scalar("SELECT status FROM ingest_jobs WHERE id=$1")
        .bind(job_id)
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert_eq!(status, "cancelled");
}

/// 手动重试重置 retry_count=0（验证 §6.3：manual_retry 重新发放自动重试额度）。
#[tokio::test]
#[ignore = "requires PG + Redis"]
async fn manual_retry_resets_retry_count() {
    let (_server, state, pid, token) = setup().await;
    let claims = llm_wiki_server::utils::verify_token(
        &format!("Bearer {}", token),
        state.config.jwt_secret(),
    )
    .unwrap();
    let uid: i32 = claims.sub.parse().unwrap();

    let job_id = ingest_queue::enqueue(&state, pid, uid, vec!["raw/retry_probe.md".into()])
        .await
        .unwrap();
    // 模拟自动重试耗尽：status=failed, retry_count=3（== max_retries 默认）
    sqlx::query("UPDATE ingest_jobs SET status='failed', retry_count=3 WHERE id=$1")
        .bind(job_id)
        .execute(&state.db)
        .await
        .unwrap();

    ingest_queue::manual_retry(&state, job_id).await.unwrap();

    let (status, rc): (String, i32) =
        sqlx::query_as("SELECT status, retry_count FROM ingest_jobs WHERE id=$1")
            .bind(job_id)
            .fetch_one(&state.db)
            .await
            .unwrap();
    assert_eq!(status, "pending");
    assert_eq!(rc, 0, "手动重试应重置 retry_count=0，got {}", rc);
}

/// 自动重试机制：worker 瞬态错时调 mark_job_retry_pending（retry_count++、pending、
/// 清 finished_at/progress/stage、重投 redis）。worker 决策依据 is_transient_job_err 另由单测覆盖。
#[tokio::test]
#[ignore = "requires PG + Redis"]
async fn mark_job_retry_pending_advances_retry_state_and_reenqueues() {
    let (_server, state, pid, token) = setup().await;
    let claims = llm_wiki_server::utils::verify_token(
        &format!("Bearer {}", token),
        state.config.jwt_secret(),
    )
    .unwrap();
    let uid: i32 = claims.sub.parse().unwrap();
    let job_id =
        ingest_queue::enqueue(&state, pid, uid, vec!["raw/auto_retry_probe.md".into()])
            .await
            .unwrap();

    // 模拟 worker 连续 3 次瞬态重试
    for attempt in 1..=3i32 {
        ingest_queue::mark_job_retry_pending(&state, job_id, &format!("transient attempt {}", attempt))
            .await
            .unwrap();
        let row: (
            String,
            i32,
            Option<chrono::DateTime<chrono::Utc>>,
            i32,
            Option<String>,
        ) = sqlx::query_as(
            "SELECT status, retry_count, finished_at, progress, stage FROM ingest_jobs WHERE id=$1",
        )
        .bind(job_id)
        .fetch_one(&state.db)
        .await
        .unwrap();
        assert_eq!(row.0, "pending", "attempt {}: status 应 pending", attempt);
        assert_eq!(row.1, attempt, "attempt {}: retry_count 应 {}", attempt, attempt);
        assert!(row.2.is_none(), "attempt {}: finished_at 必须清 NULL", attempt);
        assert_eq!(row.3, 0, "attempt {}: progress 必须清 0", attempt);
        assert!(row.4.is_none(), "attempt {}: stage 必须清 NULL", attempt);
    }

    // 重投 redis：队列里应有该 job（多次 LPUSH 至少 1 次）
    let mut redis = state.redis.get().await.unwrap();
    let members: Vec<String> = redis::cmd("LRANGE")
        .arg("ingest:queue")
        .arg(0)
        .arg(-1)
        .query_async(&mut *redis)
        .await
        .unwrap();
    assert!(
        members.iter().any(|m| m == &job_id.to_string()),
        "job 应被重投到 ingest:queue"
    );

    // 瞬态分类（worker 决策依据）：真实 LLM 5xx 报文格式应判为瞬态
    use llm_wiki_server::AppError;
    assert!(ingest_queue::is_transient_job_err(&AppError::LlmApiError(
        "step1: API error 503: upstream down".into()
    )));
    assert!(ingest_queue::is_transient_job_err(&AppError::IoError(
        std::io::Error::new(std::io::ErrorKind::TimedOut, "x")
    )));
    assert!(!ingest_queue::is_transient_job_err(&AppError::ResourceNotFound(
        "not found".into()
    )));
}

/// 部分续传：item_states 已有 done 的 source 被跳过，且计入 done_this_run——
/// 即使剩余 source 全失败，也不判 all-failed（验证 576b7b5 修复 + 部分续传语义）。
#[tokio::test]
#[ignore = "requires PG + Redis"]
async fn partial_resume_skips_done_source_and_avoids_all_failed() {
    let (_server, state, pid, _token) = setup().await;
    // 建项目存储根目录（让 raw/missing.md 走 "file not found" 而非 "project storage not found"）
    let team_id: i32 =
        sqlx::query_scalar("SELECT team_id FROM projects WHERE id=$1")
            .bind(pid)
            .fetch_one(&state.db)
            .await
            .unwrap();
    let base = format!(
        "{}/teams/{}/projects/{}",
        state.config.storage_path().trim_end_matches('/'),
        team_id,
        pid
    );
    let _ = std::fs::create_dir_all(format!("{}/raw", base));

    // 构造 job：source_paths=[done 的 + 缺失的]，item_states 已标记 done
    let job_id = uuid::Uuid::new_v4();
    let item_states = serde_json::json!([
        { "path": "raw/done_probe.md", "status": "done", "error": null }
    ]);
    sqlx::query(
        "INSERT INTO ingest_jobs (id, project_id, source_paths, status, item_states) \
         VALUES ($1, $2, ARRAY['raw/done_probe.md','raw/missing.md'], 'running', $3)",
    )
    .bind(job_id)
    .bind(pid)
    .bind(&item_states)
    .execute(&state.db)
    .await
    .unwrap();

    // 直接调 run_ingest_job（不经 worker）
    let job: llm_wiki_server::services::ingest_queue::IngestJob =
        sqlx::query_as("SELECT * FROM ingest_jobs WHERE id=$1")
            .bind(job_id)
            .fetch_one(&state.db)
            .await
            .unwrap();
    let result =
        llm_wiki_server::services::ingest_pipeline::run_ingest_job(&state, &job).await;

    // 关键断言：NOT all-failed（done_this_run 计了 already_done 的 source）→ Ok，warnings 非空
    assert!(
        result.is_ok(),
        "部分续传 + 剩余失败应返回 Ok（succeeded_with_warnings），不应 all-failed；got {:?}",
        result.err()
    );
    let res = result.unwrap();
    assert!(!res.warnings.is_empty(), "raw/missing.md 失败应产生 warning");
}

/// SSE 广播管道：subscribe() 后触发终态 emit（check_cancel→mark_cancelled→emit "job_cancelled"），
/// recv 到对应 JobEvent。这是 stream_job 的 subscribe-before-snapshot 核心逻辑（HTTP 层经烟测覆盖）。
#[tokio::test]
#[ignore = "requires PG + Redis"]
async fn job_events_broadcast_delivers_terminal_event() {
    let (_server, state, pid, _token) = setup().await;
    let job_id = uuid::Uuid::new_v4();
    sqlx::query(
        "INSERT INTO ingest_jobs (id, project_id, source_paths, status, cancel_requested) \
         VALUES ($1, $2, ARRAY['raw/sse_probe.md'], 'pending', TRUE)",
    )
    .bind(job_id)
    .bind(pid)
    .execute(&state.db)
    .await
    .unwrap();

    // ⚠️ 先 subscribe（模拟 stream_job 的 subscribe-before-snapshot）
    let mut rx = state.job_events.subscribe();
    // 触发终态：check_cancel → mark_job_cancelled → emit "job_cancelled"
    let err = ingest_queue::check_cancel(&state, job_id).await.unwrap_err();
    assert!(matches!(err, llm_wiki_server::AppError::Cancelled));

    // recv 应拿到 job_cancelled 事件
    let evt = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
        .await
        .expect("recv 超时")
        .expect("channel closed");
    assert_eq!(evt.job_id, job_id);
    assert_eq!(evt.kind, "job_cancelled");
}

/// #2 回归：update_job_stage 发 stage_changed 事件（spec §8.2 进度推送，SSE 客户端可见 stage/progress）。
#[tokio::test]
#[ignore = "requires PG + Redis"]
async fn update_job_stage_emits_stage_changed_event() {
    let (_server, state, pid, _token) = setup().await;
    let job_id = uuid::Uuid::new_v4();
    sqlx::query(
        "INSERT INTO ingest_jobs (id, project_id, source_paths, status) \
         VALUES ($1, $2, ARRAY['raw/stage_probe.md'], 'running')",
    )
    .bind(job_id)
    .bind(pid)
    .execute(&state.db)
    .await
    .unwrap();

    let mut rx = state.job_events.subscribe();
    ingest_queue::update_job_stage(&state, job_id, "parsing", 42)
        .await
        .unwrap();

    let evt = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
        .await
        .expect("recv 超时")
        .expect("channel closed");
    assert_eq!(evt.kind, "stage_changed");
    assert_eq!(evt.job_id, job_id);
    assert_eq!(evt.payload["stage"], "parsing");
    assert_eq!(evt.payload["progress"], 42);
}

/// #2 回归：mark_job_running 发 job_running 事件 + 置 status=running（worker 取到 job 时 SSE 可知 job 开始跑）。
#[tokio::test]
#[ignore = "requires PG + Redis"]
async fn mark_job_running_emits_job_running_event() {
    let (_server, state, pid, _token) = setup().await;
    let job_id = uuid::Uuid::new_v4();
    sqlx::query(
        "INSERT INTO ingest_jobs (id, project_id, source_paths, status) \
         VALUES ($1, $2, ARRAY['raw/running_probe.md'], 'pending')",
    )
    .bind(job_id)
    .bind(pid)
    .execute(&state.db)
    .await
    .unwrap();

    let mut rx = state.job_events.subscribe();
    ingest_queue::mark_job_running(&state, job_id).await.unwrap();

    let evt = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
        .await
        .expect("recv 超时")
        .expect("channel closed");
    assert_eq!(evt.kind, "job_running");
    assert_eq!(evt.job_id, job_id);

    let status: String = sqlx::query_scalar("SELECT status FROM ingest_jobs WHERE id=$1")
        .bind(job_id)
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert_eq!(status, "running");
}

/// W3（批 C）：迁移 017 幂等 + ingest_language 装配链。
/// - 迁移文件连跑两遍均成功（IF NOT EXISTS 幂等），新项目默认 NULL；
/// - load_project_ingest_context（run_ingest_job 的单查询加载口）：默认 NULL → None；
///   SQL 设值（LT 部署将执行同款 UPDATE ... WHERE id=614）→ Some。
#[tokio::test]
#[ignore = "requires PG + Redis"]
async fn migration_017_idempotent_and_language_context_roundtrip() {
    let (_server, state, pid, _token) = setup().await;

    // 迁移文件连跑两遍（幂等：IF NOT EXISTS）
    let sql = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/migrations/017_project_ingest_language.sql"
    ))
    .unwrap();
    for _ in 0..2 {
        sqlx::query(&sql).execute(&state.db).await.unwrap();
    }

    // 默认 NULL → None（不注入语言指令 = 原英文中性行为）
    let (team_id, language) =
        llm_wiki_server::services::ingest_pipeline::load_project_ingest_context(&state, pid)
            .await
            .unwrap();
    assert!(team_id > 0);
    assert!(language.is_none(), "新项目默认 NULL，got {:?}", language);

    // SQL 设值 → Some（语言值原样透传给 prompt 注入）
    sqlx::query("UPDATE projects SET ingest_language='简体中文' WHERE id=$1")
        .bind(pid)
        .execute(&state.db)
        .await
        .unwrap();
    let (_, language) =
        llm_wiki_server::services::ingest_pipeline::load_project_ingest_context(&state, pid)
            .await
            .unwrap();
    assert_eq!(language.as_deref(), Some("简体中文"));

    // 清理：回 NULL（测试项目行随 teardown 前缀清理删除，此处仅保持语义干净）
    sqlx::query("UPDATE projects SET ingest_language=NULL WHERE id=$1")
        .bind(pid)
        .execute(&state.db)
        .await
        .unwrap();
}

// ── 1308 用量上限延迟重投（021：delayed 状态 + run_at）──

// 本组用例做全局扫描（requeue_due_delayed/recover 扫全表）与负向断言（「不回队」），
// 并行同跑会在共享 live 库上互相污染（recover 的全量重投会把别组的 job 顺手 LPUSH、
// 别组刚播的 due delayed 会被本组的到期扫描一并结算）。⚠ 口径修正（M-4，2026-12-03
// 评审）：扫到残留并结算对测试是「隔离伪影」，对生产**不是**无代价等价行为——结算的
// LPUSH 落测试 Redis DB1（无消费者），真实 due delayed 行会被改成 pending 却没人消费，
// 须重启 src-server（recover）才回队。跑本组前先确认生产 delayed 计数 = 0（只读 psql）。
// 进程内串行锁：用例互斥，各自面对干净现场。
static DELAYED_TESTS_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// 精确清掉自己 job 的 enqueue 残渣（enqueue 恒 LPUSH；播种后翻 delayed 前不清，
/// 「delayed 不在队」的负向断言会撞上自己 enqueue 时的队列项）。用 LREM 只动自己的
/// id——DEL 整键会划伤同二进制并行测试的 .any() 正向断言。
async fn lrem_job(state: &llm_wiki_server::AppState, job_id: uuid::Uuid) {
    let mut redis = state.redis.get().await.unwrap();
    let _: i64 = redis::cmd("LREM")
        .arg("ingest:queue")
        .arg(0)
        .arg(job_id.to_string())
        .query_async(&mut *redis)
        .await
        .unwrap();
}

/// 带重置点的限流错误 → delayed：retry_count 不动（延迟不耗预算）、run_at≈重置点+缓冲、
/// Redis 不入队（消费者立即释放，等待靠 30s 调度 tick，不靠 worker sleep）。
#[tokio::test]
#[ignore = "requires PG + Redis"]
async fn rate_limited_with_reset_point_goes_delayed_without_retry_budget() {
    let _guard = DELAYED_TESTS_LOCK.lock().await;
    let (_server, state, pid, token) = setup().await;
    let claims = llm_wiki_server::utils::verify_token(
        &format!("Bearer {}", token),
        state.config.jwt_secret(),
    )
    .unwrap();
    let uid: i32 = claims.sub.parse().unwrap();
    let job_id = ingest_queue::enqueue(&state, pid, uid, vec!["raw/reset_probe.md".into()])
        .await
        .unwrap();
    ingest_queue::mark_job_running(&state, job_id).await.unwrap();
    // 预算耗尽（3/3）也不该挡住延迟重投——用户裁定：延迟不计入重试预算
    sqlx::query("UPDATE ingest_jobs SET retry_count=3 WHERE id=$1")
        .bind(job_id)
        .execute(&state.db)
        .await
        .unwrap();
    lrem_job(&state, job_id).await; // 清 enqueue 残渣，让下面的负向断言承重
    let job: ingest_queue::IngestJob =
        sqlx::query_as("SELECT * FROM ingest_jobs WHERE id=$1")
            .bind(job_id)
            .fetch_one(&state.db)
            .await
            .unwrap();

    // all-failed 承重形态：marker 经 step1 前缀 + join 后仍在
    let reset = chrono::Utc::now() + chrono::Duration::hours(1);
    let msg = format!(
        "all 1 source(s) failed: process raw/reset_probe.md: LLM API error: step1: Rate limited (resets at {})",
        reset.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    );
    llm_wiki_server::services::ingest_worker::handle_job_error(
        &state,
        &job,
        &llm_wiki_server::AppError::InternalError(msg),
    )
    .await;

    let (status, rc, run_at): (String, i32, Option<chrono::DateTime<chrono::Utc>>) =
        sqlx::query_as("SELECT status, retry_count, run_at FROM ingest_jobs WHERE id=$1")
            .bind(job_id)
            .fetch_one(&state.db)
            .await
            .unwrap();
    assert_eq!(status, "delayed");
    assert_eq!(rc, 3, "延迟重投不得消耗重试预算，got {}", rc);
    let run_at = run_at.expect("delayed 必有 run_at");
    assert!(run_at > chrono::Utc::now(), "run_at 应在未来，got {:?}", run_at);
    assert!(
        run_at <= reset + chrono::Duration::seconds(120),
        "run_at 应 ≈ 重置点+缓冲，got {:?} vs reset {:?}",
        run_at,
        reset
    );

    // Redis 不入队（同 job 级断言，残渣容差照 LRANGE .any 口径）
    let mut redis = state.redis.get().await.unwrap();
    let members: Vec<String> = redis::cmd("LRANGE")
        .arg("ingest:queue")
        .arg(0)
        .arg(-1)
        .query_async(&mut *redis)
        .await
        .unwrap();
    assert!(
        !members.iter().any(|m| m == &job_id.to_string()),
        "delayed job 不应回 Redis 队列"
    );
}

/// 重置点超合理性上限（5h31m，zai 是 5h 窗）→ 弃用 marker，落回退避分档
/// （预算内瞬态 → pending 重投），防时区/报文假设失效把 job 挂到遥远的未来。
#[tokio::test]
#[ignore = "requires PG + Redis"]
async fn implausible_reset_point_falls_back_to_backoff_tiers() {
    let _guard = DELAYED_TESTS_LOCK.lock().await;
    let (_server, state, pid, token) = setup().await;
    let claims = llm_wiki_server::utils::verify_token(
        &format!("Bearer {}", token),
        state.config.jwt_secret(),
    )
    .unwrap();
    let uid: i32 = claims.sub.parse().unwrap();
    let job_id = ingest_queue::enqueue(&state, pid, uid, vec!["raw/far_reset_probe.md".into()])
        .await
        .unwrap();
    ingest_queue::mark_job_running(&state, job_id).await.unwrap();
    let job: ingest_queue::IngestJob =
        sqlx::query_as("SELECT * FROM ingest_jobs WHERE id=$1")
            .bind(job_id)
            .fetch_one(&state.db)
            .await
            .unwrap();

    let far_reset = chrono::Utc::now() + chrono::Duration::hours(8);
    let _ = job_id; // 本用例不断言队列（退避分档的 mark_job_retry_pending 会入队）
    let msg = format!(
        "all 1 source(s) failed: step1: Rate limited (resets at {})",
        far_reset.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    );
    llm_wiki_server::services::ingest_worker::handle_job_error(
        &state,
        &job,
        &llm_wiki_server::AppError::InternalError(msg),
    )
    .await;

    let (status, rc): (String, i32) =
        sqlx::query_as("SELECT status, retry_count FROM ingest_jobs WHERE id=$1")
            .bind(job_id)
            .fetch_one(&state.db)
            .await
            .unwrap();
    assert_eq!(status, "pending", "弃用 marker 后应走瞬态重投，got {}", status);
    assert_eq!(rc, 1, "退避分档路径耗预算，got {}", rc);
}

/// C-1 递增退避（2026-12-03 评审）：过期重置点臂不再固定 30s——error 列残留旧 marker
/// 作「上次延迟」记忆，delay = clamp(2×(now−prev_run_at), 30s, 15min)。两分支：
/// 无旧 marker（首圈）= 30s 基数；有旧 marker（已等过一轮）= 翻倍（>30s 证明记忆生效）。
#[tokio::test]
#[ignore = "requires PG + Redis"]
async fn expired_reset_point_escalates_backoff_from_prev_marker() {
    let _guard = DELAYED_TESTS_LOCK.lock().await;
    let (_server, state, pid, token) = setup().await;
    let claims = llm_wiki_server::utils::verify_token(
        &format!("Bearer {}", token),
        state.config.jwt_secret(),
    )
    .unwrap();
    let uid: i32 = claims.sub.parse().unwrap();

    let now = chrono::Utc::now();
    // 新 marker 的重置点取 now-70s：computed = reset+60s = now-10s ≤ now → 落过期臂
    // （reset 距 now 不足 60s 会落在未来臂，测不到递增退避）。
    let marker = |at: chrono::DateTime<chrono::Utc>| {
        format!(
            "all 1 source(s) failed: step1: Rate limited (resets at {})",
            at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        )
    };

    // 场景 1：首圈（error 无旧 marker）→ 30s 基数
    let job1 = ingest_queue::enqueue(&state, pid, uid, vec!["raw/expired_first.md".into()])
        .await
        .unwrap();
    ingest_queue::mark_job_running(&state, job1).await.unwrap();
    lrem_job(&state, job1).await;
    let j1: ingest_queue::IngestJob = sqlx::query_as("SELECT * FROM ingest_jobs WHERE id=$1")
        .bind(job1)
        .fetch_one(&state.db)
        .await
        .unwrap();
    llm_wiki_server::services::ingest_worker::handle_job_error(
        &state,
        &j1,
        &llm_wiki_server::AppError::InternalError(marker(now - chrono::Duration::seconds(70))),
    )
    .await;
    let (s1, r1): (String, Option<chrono::DateTime<chrono::Utc>>) =
        sqlx::query_as("SELECT status, run_at FROM ingest_jobs WHERE id=$1")
            .bind(job1)
            .fetch_one(&state.db)
            .await
            .unwrap();
    assert_eq!(s1, "delayed");
    let r1 = r1.expect("delayed 必有 run_at");
    let d1 = (r1 - chrono::Utc::now()).num_seconds();
    assert!(
        (25..=45).contains(&d1),
        "首圈应取 30s 基数（容时钟漂移），got {}s",
        d1
    );

    // 场景 2：已等过一轮——error 列留旧 marker（重置点 now-130s → prev_run_at ≈ now-70s）
    // → delay = 2×70 ≈ 140s。若实测 ≈30s = 旧 marker 记忆未生效（C-1 退化回固定值）。
    let job2 = ingest_queue::enqueue(&state, pid, uid, vec!["raw/expired_second.md".into()])
        .await
        .unwrap();
    ingest_queue::mark_job_running(&state, job2).await.unwrap();
    lrem_job(&state, job2).await;
    sqlx::query("UPDATE ingest_jobs SET error=$2 WHERE id=$1")
        .bind(job2)
        .bind(marker(now - chrono::Duration::seconds(130)))
        .execute(&state.db)
        .await
        .unwrap();
    let j2: ingest_queue::IngestJob = sqlx::query_as("SELECT * FROM ingest_jobs WHERE id=$1")
        .bind(job2)
        .fetch_one(&state.db)
        .await
        .unwrap();
    llm_wiki_server::services::ingest_worker::handle_job_error(
        &state,
        &j2,
        &llm_wiki_server::AppError::InternalError(marker(now - chrono::Duration::seconds(70))),
    )
    .await;
    let (s2, r2): (String, Option<chrono::DateTime<chrono::Utc>>) =
        sqlx::query_as("SELECT status, run_at FROM ingest_jobs WHERE id=$1")
            .bind(job2)
            .fetch_one(&state.db)
            .await
            .unwrap();
    assert_eq!(s2, "delayed");
    let r2 = r2.expect("delayed 必有 run_at");
    let d2 = (r2 - chrono::Utc::now()).num_seconds();
    assert!(
        (90..=200).contains(&d2),
        "第二圈应翻倍 ≈140s（90-200s 容漂移），got {}s（≈30s = 旧 marker 记忆未生效）",
        d2
    );
}

/// requeue_due_delayed：到期→pending+LPUSH；未到期且未取消原地不动；到期+cancel→
/// cancelled（M-2② 清 run_at）；未到期+cancel→即时 cancelled（C-2 反悔不等 run_at）。
/// now 注入（单 tick 确定性）。
#[tokio::test]
#[ignore = "requires PG + Redis"]
async fn requeue_due_delayed_settles_only_due_jobs() {
    let _guard = DELAYED_TESTS_LOCK.lock().await;
    let (_server, state, pid, token) = setup().await;
    let claims = llm_wiki_server::utils::verify_token(
        &format!("Bearer {}", token),
        state.config.jwt_secret(),
    )
    .unwrap();
    let uid: i32 = claims.sub.parse().unwrap();
    let mut ids = Vec::new();
    for name in ["due_a", "future_b", "due_cancel_c", "future_cancel_d"] {
        let id = ingest_queue::enqueue(&state, pid, uid, vec![format!("raw/{}.md", name)])
            .await
            .unwrap();
        ids.push(id);
    }
    let (a, b, c, d) = (ids[0], ids[1], ids[2], ids[3]);
    // A：到期；B：未到期（+1h）；C：到期 + cancel_requested；D：未到期 + cancel_requested
    //（C-2：反悔不等 run_at，D 应即时 cancelled）
    sqlx::query("UPDATE ingest_jobs SET status='delayed', run_at=$2 WHERE id=$1")
        .bind(a)
        .bind(chrono::Utc::now() - chrono::Duration::seconds(60))
        .execute(&state.db).await.unwrap();
    sqlx::query("UPDATE ingest_jobs SET status='delayed', run_at=$2 WHERE id=$1")
        .bind(b)
        .bind(chrono::Utc::now() + chrono::Duration::hours(1))
        .execute(&state.db).await.unwrap();
    sqlx::query("UPDATE ingest_jobs SET status='delayed', run_at=$2, cancel_requested=TRUE WHERE id=$1")
        .bind(c)
        .bind(chrono::Utc::now() - chrono::Duration::seconds(30))
        .execute(&state.db).await.unwrap();
    sqlx::query("UPDATE ingest_jobs SET status='delayed', run_at=$2, cancel_requested=TRUE WHERE id=$1")
        .bind(d)
        .bind(chrono::Utc::now() + chrono::Duration::hours(1))
        .execute(&state.db).await.unwrap();
    // 清四个 enqueue 残渣——此后队列里「有 A 无 B/C/D」才是 requeue_due_delayed 的真实行为
    for id in [a, b, c, d] {
        lrem_job(&state, id).await;
    }

    let requeued = ingest_queue::requeue_due_delayed(&state, chrono::Utc::now()).await.unwrap();
    // 计数放宽 >=1：精确「恰好 1」在共享 live 库上本质脆弱（历史跑挂残留的 due
    // delayed 会一并结算——结算本身是调度器职责，但残留行的 LPUSH 落测试 Redis DB1
    // 无消费者，见本文件头部 M-4 口径）。「只结算到期且未取消」由 B（未到期且未取消
    // 不动）、C（到期+取消→cancelled）、D（未到期+取消→即时 cancelled）三个 job 级
    // 断言承重。
    assert!(requeued >= 1, "A 应回投（C/D 走取消不计重投数），got {}", requeued);

    let status_a: String = sqlx::query_scalar("SELECT status FROM ingest_jobs WHERE id=$1")
        .bind(a).fetch_one(&state.db).await.unwrap();
    assert_eq!(status_a, "pending");
    let (status_b, run_at_b): (String, Option<chrono::DateTime<chrono::Utc>>) =
        sqlx::query_as("SELECT status, run_at FROM ingest_jobs WHERE id=$1")
            .bind(b).fetch_one(&state.db).await.unwrap();
    assert_eq!(status_b, "delayed", "未到期 delayed 不得提前放行");
    assert!(run_at_b.is_some(), "未到期 delayed 的 run_at 不得清");
    let (status_c, run_at_c): (String, Option<chrono::DateTime<chrono::Utc>>) =
        sqlx::query_as("SELECT status, run_at FROM ingest_jobs WHERE id=$1")
            .bind(c).fetch_one(&state.db).await.unwrap();
    assert_eq!(status_c, "cancelled", "等待期取消应在到期 tick 结算为 cancelled");
    assert!(run_at_c.is_none(), "cancelled 行不得残留非 NULL run_at（M-2②）");
    let (status_d, run_at_d): (String, Option<chrono::DateTime<chrono::Utc>>) =
        sqlx::query_as("SELECT status, run_at FROM ingest_jobs WHERE id=$1")
            .bind(d).fetch_one(&state.db).await.unwrap();
    assert_eq!(status_d, "cancelled", "C-2：未到期 + cancel_requested 应即时结算为 cancelled，不等 run_at");
    assert!(run_at_d.is_none(), "D 的 run_at 亦须清");

    // A 回队
    let mut redis = state.redis.get().await.unwrap();
    let members: Vec<String> = redis::cmd("LRANGE")
        .arg("ingest:queue")
        .arg(0)
        .arg(-1)
        .query_async(&mut *redis)
        .await
        .unwrap();
    assert!(members.iter().any(|m| m == &a.to_string()), "A 应回 ingest:queue");
    assert!(!members.iter().any(|m| m == &b.to_string()), "B 不得回队");
}

/// 重启善后：recover_pending 捡到期 delayed 回队，未到期 delayed 原地不动
/// （重启不能把还没到重置点的 job 提前放行），running 崩溃残留照旧重置重投。
#[tokio::test]
#[ignore = "requires PG + Redis"]
async fn recover_pending_preserves_future_delayed_and_requeues_due() {
    let _guard = DELAYED_TESTS_LOCK.lock().await;
    let (_server, state, pid, token) = setup().await;
    let claims = llm_wiki_server::utils::verify_token(
        &format!("Bearer {}", token),
        state.config.jwt_secret(),
    )
    .unwrap();
    let uid: i32 = claims.sub.parse().unwrap();
    let mut ids = Vec::new();
    for name in ["rec_due", "rec_future", "rec_crash"] {
        let id = ingest_queue::enqueue(&state, pid, uid, vec![format!("raw/{}.md", name)])
            .await
            .unwrap();
        ids.push(id);
    }
    let (due, future, crash) = (ids[0], ids[1], ids[2]);
    sqlx::query("UPDATE ingest_jobs SET status='delayed', run_at=$2 WHERE id=$1")
        .bind(due)
        .bind(chrono::Utc::now() - chrono::Duration::seconds(60))
        .execute(&state.db).await.unwrap();
    sqlx::query("UPDATE ingest_jobs SET status='delayed', run_at=$2 WHERE id=$1")
        .bind(future)
        .bind(chrono::Utc::now() + chrono::Duration::hours(1))
        .execute(&state.db).await.unwrap();
    // crash 残留：running（上次进程死在处理中）
    sqlx::query("UPDATE ingest_jobs SET status='running' WHERE id=$1")
        .bind(crash)
        .execute(&state.db).await.unwrap();
    // 清三个 enqueue 残渣——此后「due/crash 在队、future 不在队」才是 recover 的真实行为
    for id in [due, future, crash] {
        lrem_job(&state, id).await;
    }

    llm_wiki_server::services::ingest_worker::recover_pending(&state).await.unwrap();

    let status_due: String = sqlx::query_scalar("SELECT status FROM ingest_jobs WHERE id=$1")
        .bind(due).fetch_one(&state.db).await.unwrap();
    assert_eq!(status_due, "pending", "到期 delayed 应回队");
    let (status_future, run_at_future): (String, Option<chrono::DateTime<chrono::Utc>>) =
        sqlx::query_as("SELECT status, run_at FROM ingest_jobs WHERE id=$1")
            .bind(future).fetch_one(&state.db).await.unwrap();
    assert_eq!(status_future, "delayed", "未到期 delayed 重启后须原地不动");
    assert!(run_at_future.is_some(), "未到期 delayed 的 run_at 须保留");
    let status_crash: String = sqlx::query_scalar("SELECT status FROM ingest_jobs WHERE id=$1")
        .bind(crash).fetch_one(&state.db).await.unwrap();
    assert_eq!(status_crash, "pending", "running 崩溃残留照旧重置");
}

/// delayed 手动重试：立即重投不等重置点，run_at 清 NULL，retry_count 重置 0。
#[tokio::test]
#[ignore = "requires PG + Redis"]
async fn manual_retry_accepts_delayed_and_clears_run_at() {
    let _guard = DELAYED_TESTS_LOCK.lock().await;
    let (_server, state, pid, token) = setup().await;
    let claims = llm_wiki_server::utils::verify_token(
        &format!("Bearer {}", token),
        state.config.jwt_secret(),
    )
    .unwrap();
    let uid: i32 = claims.sub.parse().unwrap();
    let job_id = ingest_queue::enqueue(&state, pid, uid, vec!["raw/manual_delayed.md".into()])
        .await
        .unwrap();
    sqlx::query("UPDATE ingest_jobs SET status='delayed', run_at=$2, retry_count=3 WHERE id=$1")
        .bind(job_id)
        .bind(chrono::Utc::now() + chrono::Duration::hours(2))
        .execute(&state.db).await.unwrap();

    ingest_queue::manual_retry(&state, job_id).await.unwrap();

    let (status, rc, run_at): (String, i32, Option<chrono::DateTime<chrono::Utc>>) =
        sqlx::query_as("SELECT status, retry_count, run_at FROM ingest_jobs WHERE id=$1")
            .bind(job_id)
            .fetch_one(&state.db)
            .await
            .unwrap();
    assert_eq!(status, "pending");
    assert_eq!(rc, 0);
    assert!(run_at.is_none(), "手动重试须清 run_at");
}
