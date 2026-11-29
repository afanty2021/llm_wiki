# 师训数据底层访问地图（2026-09-13 初版；2026-11-29 按代码现状重写）

> 只记**事实**（端点、身份规则、依赖）。管理员令牌的位置与取值不写在这里——按仓内硬约束 7 的落点配置，本页只出现变量名。

## 取数据的次序（先用工具面，直查库是例外）
1. **聚合**：`training_overview`——计划数 / 条目（看、完）/ 近 7 天 / 最近活跃 / 最近提问时间戳，不含事件 payload。
2. **单教师明细**：系统回合（cron / CLI / 管理员会话）调 `teacher_tutor_progress` 带 `wecom_userid`，拿到的是 `GET /api/v1/training/progress` 的原样返回：全部计划 + `recent_events`（最近 20 条，最新在前，**含 payload**）。`teacher_tutor_plan_list` / `teacher_tutor_profile_get` 同理。
3. **更早或全量事件才直查库**：容器 `src-server-postgres-1`（127.0.0.1:5433），表 `learning_events`，只读事务。终端命令会被 `tools/ltutor/admin-tool-guard.py` 拦截并返回一段中文说明（不是执行结果）——确需排障时按拦截提示声明后重试（显式运维动作，落 BYPASS 审计）。

## 身份规则（MCP 层，`mcp-server/src/identity.ts`）
- **WeCom 会话锁本人身份**：教师侧会话传他人 `wecom_userid` 必拒（`session identity is locked; no override, no retry`）。拒绝语义未变时勿重试。
- **非 WeCom 会话一律系统模式**：args 里的 `wecom_userid` 必填且按参数采信（`identity_source="system"`）——**传错 id 就查错人**，目标 id 只取 `teacher_tutor_roster_search` 的返回值，绝不猜。
- **例外**：`teacher_tutor_plan_create` 在 admin / owner 会话带 `wecom_userid` 可为他人建计划（`identity_source="supervisor"`）。

## API 端点（src-server，Rust）
- 路由全表：`src-server/src/routes/training.rs`（根 workspace 的 `crates/` 下没有 src-server 代码）。
- 管理总览：`GET /api/v1/training/overview`，header `x-training-admin-token`。令牌缺失或错误 → **401 + JSON 错误体**（`AUTH_INVALID`），不是 400 空 body。
- **打错路径的坑**：不存在的 GET 路径会回落到前端 SPA，返回 **HTTP 200 + HTML**（2026-11-29 实测 `GET /api/v1/training/admin/overview` 即如此），不是 404——判成功前先看 content-type。不存在的 POST 路径才是 405（`POST /api/v1/pages/embed` 实测）。
- src-server **没有 `pages/embed` 路由**（桌面 api_server 专属）：`teacher_tutor_web_clip` 的编排里 `embedPage` 是 no-op，页写入时服务端已顺带维护向量。别对 src-server 调 embed。
- 教师端点（`require_auth`，token 即本人）：`POST /events`（仅 event_type="ask"）、`GET /progress`、plans / items CRUD。
- `POST /api/v1/training/bind` 对**已绑定**账号会轮换其全部活跃 refresh token（旧 token 全废）——任何每次都重新 bind 的客户端（如一次性脚本）都会把该账号的其他登录登出；MCP 凭证链会复用已取到的 token。
- MCP 客户端实现：`mcp-server/src/api-client.ts`（各端点注释）、`mcp-server/src/admin.ts`（training_overview）、`mcp-server/src/training.ts`（`teacher_tutor_*` 工具面）。环境变量名：`LLM_WIKI_API_BASE_URL`、`TRAINING__ADMIN_TOKEN`、`TRAINING__PROJECT_ID`；api-client 的 `DEFAULT_API_BASE_URL` 端口是 19828，不是 8080，以运行环境为准。

## 数据模型
- ask 事件表：`learning_events (user_id, event_type, payload, created_at)`；payload 为任意 JSON（提问上下文），POST /events 缺省落 `{}`。
- 事件类型 DB CHECK 允许 view / seen / complete / plan_created，但 API 只收 ask。

## src-server 数据库依赖 Docker（2026-10-10 实测）
- `training_overview` 报 `LLM Wiki API 500: Database error` 时，src-server 进程本身通常活着（launchd KeepAlive），根因多是 **Docker Desktop 未运行**——Postgres(127.0.0.1:5433) 与 Redis(6380) 跑在 docker-compose 容器里（`src-server-postgres-1` / `src-server-redis-1`，restart: unless-stopped）。
- 恢复：`open -a Docker` → 轮询 `docker info` 等守护进程（实测 ~15s）→ 容器随 daemon 自启并数秒内 healthy → overview 即恢复，无需动 launchctl。
- 判别：不带令牌打 overview 应得 **401**（服务活着）；得 500 才去查 Docker。src-server 由 launchd 管理（服务名 `wiki.src-server`）。
