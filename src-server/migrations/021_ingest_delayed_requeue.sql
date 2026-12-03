-- 021: ingest 1308 用量上限延迟重投——delayed 状态 + run_at 到期时间。
-- llm_stream 429 分支此前丢弃 body（zai 1308 报文带「限额将在 YYYY-MM-DD HH:MM:SS 重置」），
-- 5 小时窗内的限流只能永久 failed、人工重提。现 worker 解析重置点 → mark_job_delayed
-- （status='delayed'，不耗重试预算），30s 调度 tick 扫 run_at 到期重投；
-- 重启由 recover_pending 兜底（到期才重投，未到期 delayed 原地不动）。
-- status 无 CHECK 约束（004 定义 VARCHAR(20)、012 只放宽到 40），'delayed' 直接可用。

ALTER TABLE ingest_jobs ADD COLUMN IF NOT EXISTS run_at TIMESTAMPTZ;
CREATE INDEX IF NOT EXISTS idx_ingest_jobs_delayed ON ingest_jobs (run_at) WHERE status = 'delayed';
