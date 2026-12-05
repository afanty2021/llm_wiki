/**
 * teacher-tutor 工具组（src-server 形态）+ 教师凭证持有。
 *
 * - TeacherCredentialStore：~/.llm-wiki-mcp/teachers.json（600，目录 700）持久化
 *   {wecom_userid: {refreshToken, userId}}；内存 access 缓存提前 60s 过期；
 *   miss → POST /api/v1/auth/refresh（single-flight：并发同 userid 只发一次）；
 *   refresh 失败 → POST /api/v1/training/bind（TRAINING__ADMIN_TOKEN）重建/轮换。
 * - 18 个 src-server 工具：16 个 teacher_tutor_*（其中 teacher_tutor_listening_audio
 *   为本地 TTS 合成、teacher_tutor_mindmap 为本地 graphviz/markmap 渲染、
 *   teacher_tutor_worksheet 为本地 Chrome 截图渲染、teacher_tutor_pptx 为本地
 *   pptxgenjs 渲染，均不经 src-server API；
 *   teacher_tutor_video_search / teacher_tutor_roster_search 为 T2 主管检索工具；
 *   teacher_tutor_web_clip 为网页剪藏——取回/提取走 web-clip.ts（SSRF 门+钉 IP
 *   fetch+Readability），写链走 src-server API，token 经凭证链注入）
 *   + 重写的 llm_wiki_search /
 *   llm_wiki_read_file（GET /api/v1/search?project_id、GET /api/v1/files/:id/read?path=）。
 *   project_id 取 env TRAINING__PROJECT_ID；token 全部由 store 注入，绝不进工具返回值。
 * - 身份硬闸（M3 T2）：13 工具统一入口 resolveIdentityForTool（分发层包装）——先走
 *   identity.ts 的 resolveIdentity 三出口；T2 起白名单工具（SUPERVISION_TOOLS）在
 *   wecom 会话身份与 args wecom_userid 冲突时先查会话者角色（member-role），
 *   admin/owner 会话经 resolveIdentityWithSupervision 代目标教师执行，非 admin/
 *   404/查询失败三臂全部照拒（fail-closed）；roster_search 另设工具级 admin 闸。
 *   同步纯判定全在 identity.ts（白名单常量在分发层，决策③），返回值尾部追加
 *   identity_source（"user"|"system"|"supervisor"）。
 */
import { chmodSync, mkdirSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs"
import { homedir } from "node:os"
import path from "node:path"

import {
  ApiNotFoundError,
  LlmWikiApiClient,
  type ApiAuthResponse,
  type ApiSearchResult,
} from "./api-client.js"
import {
  hasWecomSessionIdentity,
  IdentityMismatchError,
  MetaLike,
  resolveIdentity,
  resolveIdentityWithSupervision,
  type ResolvedIdentity,
  sessionWecomUserid,
  ToolArgumentError,
} from "./identity.js"
import {
  synthesizeListeningAudio,
  type DialogueLine,
  type ListeningSynthResult,
} from "./listening-audio.js"
import {
  normalizeOutline,
  outlineCapsError,
  OutlineFormatError,
  type MindmapOutline,
  type MindmapRenderResult,
} from "./mindmap.js"
import { renderMindmapAuto } from "./mindmap-markmap.js"
import {
  normalizeWorksheet,
  worksheetCapsError,
  WorksheetFormatError,
  renderWorksheet,
  type WorksheetDoc,
  type WorksheetRenderResult,
} from "./worksheet.js"
import {
  normalizePptx,
  pptxCapsError,
  PptxFormatError,
  renderPptx,
  type PptxDoc,
  type PptxRenderResult,
} from "./pptx.js"
import {
  extractMedia,
  isAllowedMediaPath,
  type MediaExtractResult,
} from "./media-extract.js"
import {
  CLIP_SNIPPET_UNTRUSTED_NOTICE,
  MANUAL_PROBE_BUDGET_MS,
  MAX_CLIP_TITLE_CHARS,
  fetchWithGuards,
  orchestrateClip,
  orchestrateManualClip,
  sanitizeClipTitle,
  WebClipError,
  type ClipApiLike,
  type ClipOutcome,
  type FetchGuardResult,
  type WebClipIo,
} from "./web-clip.js"

// ToolArgumentError 定义迁至 identity.ts（resolveIdentity 需抛出同款类）；
// 此再导出保持既有 import 路径（index.ts 仍从 training.js 取）。
export { ToolArgumentError }

export const DEFAULT_TEACHER_STORE_PATH = path.join(homedir(), ".llm-wiki-mcp", "teachers.json")
export const DEFAULT_PUBLIC_T_BASE = "http://127.0.0.1:8080"
export const MAX_TEXT_BYTES = 120_000
const ACCESS_EARLY_EXPIRY_MS = 60_000

// 听力音频量级闸（计划 3.3 / 评审 M3）：超限走正常文本引导（应用级输入问题
// 不进熔断器，同 record_ask 前例），模型可分段或与教师确认精简。
export const LISTENING_MAX_LINES = 60
export const LISTENING_MAX_TOTAL_CHARS = 3000
export const LISTENING_MAX_LINE_CHARS = 600

// ── 主管越权门（T2 视频学习任务，计划 §2.1/§2.2）──

/** 主管 override 白名单（决策③：白名单常量在分发层，identity.ts 不持有工具名概念）。
 * 仅这三个工具在「wecom 会话身份 ≠ args wecom_userid」冲突时先查会话者角色
 * （member-role），admin/owner 会话可代目标教师执行；其余工具冲突照旧硬拒，
 * 且无身份冲突（正常教师流量）零额外查询（决策②：仅 mismatch 才查）。 */
export const SUPERVISION_TOOLS: readonly string[] = [
  "teacher_tutor_plan_create",
  "teacher_tutor_plan_list",
  "teacher_tutor_video_search",
]

const ROSTER_SEARCH_TOOL = "teacher_tutor_roster_search"

// ── TeacherCredentialStore ──

interface StoredTeacher {
  refreshToken: string
  userId: number
}

type TeacherStoreFile = Record<string, StoredTeacher>

interface CachedAccess {
  accessToken: string
  expiresAtMs: number
}

export interface TeacherCredentialStoreOptions {
  client?: LlmWikiApiClient
  baseUrl?: string
  adminToken?: string
  storePath?: string
  fetchImpl?: typeof fetch
  /** 可注入时钟（测试缓存提前过期）。 */
  now?: () => number
}

export class TeacherCredentialStore {
  private readonly client: LlmWikiApiClient
  private readonly adminToken: string
  private readonly storePath: string
  private readonly now: () => number
  private readonly accessCache = new Map<string, CachedAccess>()
  private readonly inflight = new Map<string, Promise<CachedAccess>>()
  private loaded: TeacherStoreFile | null = null

  constructor(options: TeacherCredentialStoreOptions = {}) {
    this.client = options.client
      ?? new LlmWikiApiClient({ baseUrl: options.baseUrl, fetchImpl: options.fetchImpl })
    this.adminToken = (options.adminToken ?? process.env.TRAINING__ADMIN_TOKEN ?? "").trim()
    this.storePath = (options.storePath ?? process.env.TEACHER_STORE_PATH ?? DEFAULT_TEACHER_STORE_PATH).trim()
      || DEFAULT_TEACHER_STORE_PATH
    this.now = options.now ?? Date.now
  }

  /**
   * 取该教师的 access token：内存缓存（提前 60s 过期）→ refresh（single-flight）
   * → refresh 失败回落 bind（重建档案 + 轮换全部活跃 refresh）。
   */
  async getAccess(wecomUserid: string): Promise<string> {
    const userid = wecomUserid.trim()
    if (!userid) throw new Error("wecom_userid is required")
    const cached = this.accessCache.get(userid)
    if (cached && this.now() < cached.expiresAtMs - ACCESS_EARLY_EXPIRY_MS) {
      return cached.accessToken
    }
    const pending = this.inflight.get(userid)
    if (pending) return (await pending).accessToken

    const flight = this.refreshOrBind(userid)
    // single-flight：同 userid 并发只发一次网络调用；落定后清理 in-flight 槽位
    const wrapped = flight.finally(() => {
      if (this.inflight.get(userid) === wrapped) this.inflight.delete(userid)
    })
    this.inflight.set(userid, wrapped)
    return (await wrapped).accessToken
  }

  /** 丢弃内存 access 缓存（如 API 401 后强制重取）。 */
  invalidate(wecomUserid: string): void {
    this.accessCache.delete(wecomUserid.trim())
  }

  /** x-training-admin-token 只读出口（T2 主管门：member-role / media/search /
   * roster 查询与 bind 回落同源同 token；测试 stub 仅主管门路径需要实现它）。 */
  getAdminToken(): string {
    return this.adminToken
  }

  private async refreshOrBind(userid: string): Promise<CachedAccess> {
    const stored = this.loadStore()[userid]
    if (stored?.refreshToken) {
      try {
        return this.cacheAccess(userid, await this.client.authRefresh(stored.refreshToken))
      } catch {
        // refresh 失败（过期/被轮换/吊销）→ bind 幂等重建档案并轮换
      }
    }
    return this.cacheAccess(userid, await this.client.trainingBind(userid, this.adminToken))
  }

  private cacheAccess(userid: string, auth: ApiAuthResponse): CachedAccess {
    const entry: CachedAccess = {
      accessToken: auth.access_token,
      expiresAtMs: this.now() + auth.expires_in * 1000,
    }
    this.accessCache.set(userid, entry)
    this.persist(userid, { refreshToken: auth.refresh_token, userId: auth.user.id })
    return entry
  }

  private loadStore(): TeacherStoreFile {
    if (this.loaded) return this.loaded
    try {
      const parsed: unknown = JSON.parse(readFileSync(this.storePath, "utf8"))
      this.loaded = parsed && typeof parsed === "object" && !Array.isArray(parsed)
        ? parsed as TeacherStoreFile
        : {}
    } catch {
      this.loaded = {}
    }
    return this.loaded
  }

  private persist(userid: string, cred: StoredTeacher): void {
    const store = this.loadStore()
    store[userid] = cred
    this.loaded = store
    const dir = path.dirname(this.storePath)
    mkdirSync(dir, { recursive: true })
    chmodSync(dir, 0o700)
    // 原子写：先写同目录临时文件（同样 600），再 rename 替换（POSIX 同目录 rename 原子）。
    // 直接 writeFileSync 目标路径会在中途崩溃/磁盘满时留下截断 JSON，loadStore 吞解析错
    // 返回 {} → 全部教师各触发一次 bind + 服务端轮换。临时文件名含 pid+时间戳防并发互踩。
    const tmpPath = `${this.storePath}.tmp-${process.pid}-${Date.now()}`
    writeFileSync(tmpPath, `${JSON.stringify(store, null, 2)}\n`, { mode: 0o600 })
    chmodSync(tmpPath, 0o600)
    try {
      renameSync(tmpPath, this.storePath)
    } catch (err) {
      rmSync(tmpPath, { force: true })
      throw err
    }
  }
}

// ── 工具定义与 handler ──

export interface ToolDefinition {
  name: string
  description: string
  inputSchema: {
    type: "object"
    properties: Record<string, unknown>
    required?: string[]
    additionalProperties: false
  }
}

export type ToolOutput = { content: Array<{ type: "text"; text: string }> }

export type SrcToolHandler = (args: Record<string, unknown>, meta?: MetaLike) => Promise<ToolOutput>

export interface SrcServerHandlerDeps {
  client: LlmWikiApiClient
  store: TeacherCredentialStore
  /** env TRAINING__PROJECT_ID（数值），惰性解析。 */
  getProjectId: () => number
  /** env PUBLIC_T_BASE（默认 http://127.0.0.1:8080）。 */
  getPublicTBase: () => string
  /** 听力音频合成（本地 TTS 管线；可注入 mock 供测试）。 */
  synthesize?: (dialogue: DialogueLine[], options: { speed?: number; title?: string }) => Promise<ListeningSynthResult>
  /** 思维导图渲染（本地 graphviz 管线；可注入 mock 供测试）。 */
  renderMindmap?: (outline: MindmapOutline) => Promise<MindmapRenderResult>
  /** 学案海报渲染（本地 Chrome 截图管线；可注入 mock 供测试）。 */
  renderWorksheet?: (doc: WorksheetDoc) => Promise<WorksheetRenderResult>
  /** 课件 PPT 渲染（本地 pptxgenjs 管线；可注入 mock 供测试）。 */
  renderPptx?: (doc: PptxDoc, outDir?: string) => Promise<PptxRenderResult>
  /** 素材提取（本地 ffmpeg/whisper 管线；可注入 mock 供测试）。 */
  mediaExtract?: (raw: { media_path: unknown; want?: unknown }) => Promise<MediaExtractResult>
  /** 网页剪藏编排（取回+提取+写链全管线；可注入 mock 供测试——生产缺省
   * orchestrateClip + 凭证链 token 持有 client，见 handler 内组装）。 */
  webClip?: (url: string, actor: string, token: string) => Promise<ClipOutcome>
  /** 手工正文直入编排（web-clip.ts orchestrateManualClip；可注入 mock 供测试——生产缺省
   * 同 webClip 的 io 组装，另注入短预算 probeHtml 供来源闸探针）。2026-11-29 新增：验证码墙
   * 通道改为服务内复用凭证链令牌，替代一次性脚本「每运行一次 bind 轮换管理员全部 refresh
   * token」的代价。 */
  webClipManual?: (url: string, title: string, body: string, actor: string, token: string) => Promise<ClipOutcome>
  /** 是否开放 teacher_tutor_web_clip 手工正文直入（默认 false：普通教师 lt-tutor profile 关闭，
   * 仅主 profile 通过 TRAINING__ALLOW_MANUAL_CLIP=1 开启；I-4 选 B 硬门控）。 */
  allowManualClip?: boolean
}

/**
 * 解析 env TRAINING__ALLOW_MANUAL_CLIP（默认关闭，仅 "1" / "true" 开启）：
 * 普通教师端 lt-tutor profile 不配即硬关，避免暴露或误调手工直入模式。
 */
export function isManualClipAllowed(
  env: { TRAINING__ALLOW_MANUAL_CLIP?: string } = process.env,
): boolean {
  const raw = (env.TRAINING__ALLOW_MANUAL_CLIP ?? "").trim().toLowerCase()
  return raw === "1" || raw === "true"
}

// wecom_userid 在 schema 可选声明、不进 required（2026-09-05 修订 08-24 加固）：
// wecom 教师会话身份由 Hermes `_meta` 注入、identity.ts 锁定，勿传（描述明示；
// 模型仍硬传且与会话不符时 identity 锁照常拒绝，纵深防御保留）；cron/运维系统
// 回合必传——glm-5.3-flash 严格遵循 schema，不声明就不会 emit，08-24 的
// 「完全不暴露」形态曾致周报 cron -32602 通道断裂（422b42f2 根修）。08-24
// 不暴露的缘由是弱回退模型照抄示例值硬传（-32602 ×4 触发熔断假故障），现描述
// 文本无示例值且身份锁兜底，风险窗口收窄为「弱模型顶班 + 从上下文抄他人 id」。
// 契约由 identity.test.ts 可选声明测试钉住；handler 直读 args 的透传前提见
// index.ts CallToolRequestSchema 处注释。

/** src-server 形态下重写的 2 个通用工具（project_id 来自 env，token 经 store 注入）。 */
export function srcServerToolDefinitions(): ToolDefinition[] {
  return [
    {
      name: "llm_wiki_search",
      description: "Search the training wiki project using the src-server hybrid keyword/vector search endpoint (GET /api/v1/search).",
      inputSchema: {
        type: "object",
        properties: {
          wecom_userid: { type: "string", description: "系统/cron 回合必填（目标教师企微 id）；wecom 教师会话勿传——身份已由会话锁定，传错会被拒。" },
          query: { type: "string", description: "Search query." },
          limit: { type: "number", description: "Maximum results (server clamps 1..50; omitted → 5)." },
        },
        required: ["query"],
        additionalProperties: false,
      },
    },
    {
      name: "llm_wiki_read_file",
      description: "Read a wiki page (by the exact path returned by search — concepts/…, transcripts/…) or a source document (sources/…, raw/sources/…) from the training wiki project. Returns the page body with its source-document paths, useful for deeper quoting.",
      inputSchema: {
        type: "object",
        properties: {
          wecom_userid: { type: "string", description: "系统/cron 回合必填（目标教师企微 id）；wecom 教师会话勿传——身份已由会话锁定，传错会被拒。" },
          path: { type: "string", description: "Project-relative page or file path, exactly as returned by search (e.g. concepts/lexical-approach.md or sources/transcripts/….md)." },
        },
        required: ["path"],
        additionalProperties: false,
      },
    },
  ]
}

/** 16 个 teacher_tutor_* 工具（教师交互工具首参一律 wecom_userid；video_search/
 *  roster_search（T2 主管检索）与 web_clip（Task 3+4 剪藏，会话身份即收藏人）
 *  无该参数）。 */
export function trainingToolDefinitions(options?: { allowManualClip?: boolean }): ToolDefinition[] {
  const allowManualClip = options?.allowManualClip === true
  return [
    {
      name: "teacher_tutor_profile_get",
      description: "读取教师档案（subject / grade_levels / goals / interests / onboarding_state）。",
      inputSchema: {
        type: "object",
        properties: {
          wecom_userid: { type: "string", description: "系统/cron 回合必填（目标教师企微 id）；wecom 教师会话勿传——身份已由会话锁定，传错会被拒。" },
        },
        additionalProperties: false,
      },
    },
    {
      name: "teacher_tutor_profile_put",
      description: "部分更新教师档案（仅传入字段被更新；onboarding_state 仅 pending→surveyed）。",
      inputSchema: {
        type: "object",
        properties: {
          wecom_userid: { type: "string", description: "系统/cron 回合必填（目标教师企微 id）；wecom 教师会话勿传——身份已由会话锁定，传错会被拒。" },
          display_name: { type: "string", description: "显示名（≤100 chars）" },
          subject: { type: "string", description: "任教科目（≤100 chars）" },
          grade_levels: { type: "array", items: { type: "string" }, description: "任教年级" },
          goals: { type: "array", items: { type: "string" }, description: "学习目标" },
          interests: { type: "array", items: { type: "string" }, description: "兴趣点" },
          onboarding_state: { type: "string", enum: ["pending", "surveyed"] },
        },
        additionalProperties: false,
      },
    },
    {
      name: "teacher_tutor_record_ask",
      description: "上报一次教师提问事件（event_type=ask，payload 为提问上下文 JSON）。",
      inputSchema: {
        type: "object",
        properties: {
          wecom_userid: { type: "string", description: "系统/cron 回合必填（目标教师企微 id）；wecom 教师会话勿传——身份已由会话锁定，传错会被拒。" },
          payload: { type: "object", description: "提问上下文，必含提问文本（任一字符串值 ≥2 字符，如 {question: \"…\"}）；空对象/纯数字/省略均会被拒不计。" },
        },
        additionalProperties: false,
      },
    },
    {
      name: "teacher_tutor_plan_create",
      description: "创建学习计划（返回 {plan, items, link}，link 为可直接分享的完整 /s/ 短链——短链永活，点开时系统现签短期凭证）。period_key 幂等：同 (user, origin, period_key) 重复创建返回既有计划。管理员（admin）会话可带 wecom_userid 指定目标教师（为谁建清单）。",
      inputSchema: {
        type: "object",
        properties: {
          wecom_userid: { type: "string", description: "默认本人（admin 主管会话可传目标教师企微 id 为其建计划）；系统/cron 回合必填；非 admin 会话传他人 id 会被拒。" },
          title: { type: "string", description: "计划标题（非空，≤200 chars）" },
          reason: { type: "string", description: "创建理由" },
          origin: { type: "string", enum: ["chat", "weekly"] },
          period_key: { type: "string", description: "幂等键（≤20 chars，如 2026-W34）" },
          items: {
            type: "array",
            description: "计划条目",
            items: {
              type: "object",
              properties: {
                kind: { type: "string", enum: ["wiki_page", "media"] },
                target_ref: { type: "string", description: "wiki 页相对路径或 media slug" },
                timecode_start_s: { type: "number" },
                timecode_end_s: { type: "number" },
                label: { type: "string", description: "条目标题（≤200 chars）" },
              },
              required: ["kind", "target_ref", "label"],
              additionalProperties: false,
            },
          },
        },
        required: ["title", "origin", "items"],
        additionalProperties: false,
      },
    },
    {
      name: "teacher_tutor_plan_list",
      description: "列出教师的全部学习计划（created_at DESC，含 items 计数）。默认本人；主管（admin）会话可传 wecom_userid 查指定教师的清单。",
      inputSchema: {
        type: "object",
        properties: {
          wecom_userid: { type: "string", description: "默认本人（admin 主管会话可传目标教师企微 id 查其清单）；系统/cron 回合必填；非 admin 会话传他人 id 会被拒。" },
          status: { type: "string", enum: ["active", "archived"] },
        },
        additionalProperties: false,
      },
    },
    {
      name: "teacher_tutor_item_complete",
      description: "标记计划条目完成（幂等；单调投影不回退）。",
      inputSchema: {
        type: "object",
        properties: {
          wecom_userid: { type: "string", description: "系统/cron 回合必填（目标教师企微 id）；wecom 教师会话勿传——身份已由会话锁定，传错会被拒。" },
          item_id: { type: "number", description: "learning_items.id" },
        },
        required: ["item_id"],
        additionalProperties: false,
      },
    },
    {
      name: "teacher_tutor_plan_link",
      description: "取计划的全新 /s/ 短链（短链永活、点开时系统现签短期凭证；旧链打不开多为隧道/网络问题。返回完整 URL）。",
      inputSchema: {
        type: "object",
        properties: {
          wecom_userid: { type: "string", description: "系统/cron 回合必填（目标教师企微 id）；wecom 教师会话勿传——身份已由会话锁定，传错会被拒。" },
          plan_id: { type: "number", description: "learning_plans.id" },
        },
        required: ["plan_id"],
        additionalProperties: false,
      },
    },
    {
      name: "teacher_tutor_progress",
      description: "学习进度总览：全部计划（含 items 计数）+ 最近 20 条学习事件。",
      inputSchema: {
        type: "object",
        properties: {
          wecom_userid: { type: "string", description: "系统/cron 回合必填（目标教师企微 id）；wecom 教师会话勿传——身份已由会话锁定，传错会被拒。" },
        },
        additionalProperties: false,
      },
    },
    {
      name: "teacher_tutor_listening_audio",
      description: "把英文对话/朗读材料合成为听力教学音频 mp3（双人声：A=女声 B=男声，行间留白 0.7s；可慢速）。返回含 MEDIA: 行——最终回复必须原样回显该行，音频才会送达教师。用于教师发图片或文字要求生成听力音频的场景。",
      inputSchema: {
        type: "object",
        properties: {
          wecom_userid: { type: "string", description: "系统/cron 回合必填（目标教师企微 id）；wecom 教师会话勿传——身份已由会话锁定，传错会被拒。" },
          dialogue: {
            type: "array",
            description: "按朗读顺序的对话行；speaker=\"A\"|\"B\" 为双人对话，省略/null=旁白（女声读）。总量 ≤60 行且 ≤3000 字符，单行 ≤600 字符。",
            items: {
              type: "object",
              properties: {
                speaker: { type: "string", enum: ["A", "B"], description: "说话人（省略=旁白）" },
                text: { type: "string", description: "该行英文原文" },
              },
              required: ["text"],
              additionalProperties: false,
            },
          },
          speed: { type: "number", description: "语速倍率 0.5-1.5，默认 1.0；慢速听力版用 0.85" },
          title: { type: "string", description: "音频文件名主题（自动清洗，如 Unit3-对话）" },
        },
        required: ["dialogue"],
        additionalProperties: false,
      },
    },
    {
      name: "teacher_tutor_mindmap",
      description: "把知识点结构渲染成思维导图 PNG 图片（本地 graphviz 渲染，中文完好）。返回含 MEDIA: 行——最终回复必须原样回显该行，图片才会送达教师。outline 必须基于 search/read_file 取到的真实课文内容构造，勿编造课文外内容。用于教师要求生成思维导图/知识结构图的场景。",
      inputSchema: {
        type: "object",
        properties: {
          wecom_userid: { type: "string", description: "系统/cron 回合必填（目标教师企微 id）；wecom 教师会话勿传——身份已由会话锁定，传错会被拒。" },
          title: { type: "string", description: "中心主题（1-60 字符），同时作为导图根节点标签" },
          root: {
            type: "object",
            description: "分支树（递归结构）：root.children 为一级分支数组，每个分支 {label: string(1-40字符), children?: [同结构]}。整图 ≤5 层（含主题）且 ≤60 个节点，超限会被拒并要求拆分。",
            properties: {
              children: {
                type: "array",
                description: "一级分支列表；元素为 {label, children?} 递归结构",
                items: {
                  type: "object",
                  properties: {
                    label: { type: "string", description: "分支标签（1-40 字符）" },
                    // 递归不可在 JSON Schema 内闭合表示（评审 I2）：声明 children 口子、
                    // 不设 additionalProperties:false——深层结构交给运行时 normalizeOutline 校验。
                    children: { type: "array", description: "更深分支（递归同构，运行时校验层级与数量）" },
                  },
                  required: ["label"],
                },
              },
            },
            additionalProperties: false,
          },
        },
        required: ["title", "root"],
        additionalProperties: false,
      },
    },
    {
      name: "teacher_tutor_worksheet",
      description: "把知识点排成一张学案/练习海报 PNG（暖纸金框卡片版式，填空/勾选/表格等题型，中文完好）。返回含 MEDIA: 行——最终回复必须原样回显该行，图片才会送达教师。内容必须基于 search/read_file 取到的真实课文构造，勿编造课文外内容。老师发来试卷/课文/学案图片要求出学案时：先用 vision_analyze 转写图片中的文字内容，再基于转写文本构造本工具的入参（勿用 execute_code 等代码工具做 OCR）。用于教师要求出学案/练习纸/知识海报的场景。",
      inputSchema: {
        type: "object",
        properties: {
          wecom_userid: { type: "string", description: "系统/cron 回合必填（目标教师企微 id）；wecom 教师会话勿传——身份已由会话锁定，传错会被拒。" },
          title: { type: "string", description: "学案标题（1-40 字符）：直接用主题名（如「一般过去时 The Past Simple Tense」），勿带「学案」等文档类型字样" },
          subtitle: { type: "string", description: "副标题（≤60 字符，可选）" },
          theme: { type: "string", enum: ["nature"], description: "视觉主题，v1 仅 nature（缺省即 nature）" },
          footer: { type: "string", description: "页脚提示（≤60 字符，可选，如完成后交给老师）" },
          sections: {
            type: "array",
            description: "内容卡片，2-4 张（少或多都会被拒）",
            items: {
              type: "object",
              properties: {
                heading: { type: "string", description: "卡片标题（1-30 字符）" },
                icon: { type: "string", description: "卡片角标 emoji（可选，1 个）" },
                blocks: {
                  type: "array",
                  description: "内容块 1-4 个，六型判别联合（type 字段区分）",
                  items: {
                    anyOf: [
                      {
                        type: "object",
                        properties: {
                          type: { type: "string", enum: ["text"], description: "叙述行" },
                          text: { type: "string", description: "行文本（1-120 字符）" },
                        },
                        required: ["type", "text"],
                        additionalProperties: false,
                      },
                      {
                        type: "object",
                        properties: {
                          type: { type: "string", enum: ["fill"], description: "虚线填空行" },
                          items: {
                            type: "array",
                            description: "≤4 行",
                            items: {
                              type: "object",
                              properties: {
                                before: { type: "string", description: "空线前文本（1-60 字符）" },
                                after: { type: "string", description: "空线后文本（≤60 字符，可省略）" },
                              },
                              required: ["before"],
                              additionalProperties: false,
                            },
                          },
                        },
                        required: ["type", "items"],
                        additionalProperties: false,
                      },
                      {
                        type: "object",
                        properties: {
                          type: { type: "string", enum: ["boxfill"], description: "虚框填空行" },
                          items: {
                            type: "array",
                            description: "≤4 行",
                            items: {
                              type: "object",
                              properties: {
                                before: { type: "string", description: "空框前文本（1-60 字符）" },
                                after: { type: "string", description: "空框后文本（≤60 字符，可省略）" },
                              },
                              required: ["before"],
                              additionalProperties: false,
                            },
                          },
                        },
                        required: ["type", "items"],
                        additionalProperties: false,
                      },
                      {
                        type: "object",
                        properties: {
                          type: { type: "string", enum: ["numbered"], description: "编号+空线行" },
                          items: {
                            type: "array",
                            description: "≤4 行",
                            items: {
                              type: "object",
                              properties: {
                                before: { type: "string", description: "该行题干（1-60 字符）——勿自带题号（工具自动编号），如「She (go) to school yesterday.」" },
                              },
                              required: ["before"],
                              additionalProperties: false,
                            },
                          },
                        },
                        required: ["type", "items"],
                        additionalProperties: false,
                      },
                      {
                        type: "object",
                        properties: {
                          type: { type: "string", enum: ["checklist"], description: "勾选项" },
                          items: {
                            type: "array",
                            description: "≤6 项",
                            items: { type: "string", description: "选项文本（1-30 字符）" },
                          },
                        },
                        required: ["type", "items"],
                        additionalProperties: false,
                      },
                      {
                        type: "object",
                        properties: {
                          type: { type: "string", enum: ["table"], description: "表格（课表/对照表）" },
                          headers: {
                            type: "array",
                            description: "表头 ≤5 列",
                            items: { type: "string", description: "列名（1-12 字符）" },
                          },
                          rows: {
                            type: "array",
                            description: "数据行 ≤4 行，每行单元格数与表头一致",
                            items: {
                              type: "array",
                              items: { type: "string", description: "单元格（≤12 字符）" },
                            },
                          },
                        },
                        required: ["type", "headers", "rows"],
                        additionalProperties: false,
                      },
                    ],
                  },
                },
              },
              required: ["heading", "blocks"],
              additionalProperties: false,
            },
          },
        },
        required: ["title", "sections"],
        additionalProperties: false,
      },
    },
    {
      name: "teacher_tutor_pptx",
      description: "把知识点做成可编辑的课件 PPT 文件（16:9，中文完好；封面自动生成，总页数=内容页+1；四种锁定版式：要点页/章节过渡页/左右对比页/整幅配图页；warm/ink 两套预设主题；每页可带结构化讲稿备注进演讲者备注栏；支持封面音频播放器——素材路径取自 media_extract 提取产物或系统素材注记行）。返回含 MEDIA: 行——最终回复必须原样回显该行，文件才会送达教师（.pptx 文件消息，点击下载后可用 Office/WPS 打开编辑）。内容必须基于 search/read_file 取到的真实材料构造，勿编造材料外内容。老师发来的视频/音频素材：先用 teacher_tutor_media_extract 提取内容（≤15 分钟，超长请引导截片段或入库），再基于提取结果构造本工具入参。用于教师要求做课件/出 PPT/幻灯片的场景。",
      inputSchema: {
        type: "object",
        properties: {
          wecom_userid: { type: "string", description: "系统/cron 回合必填（目标教师企微 id）；wecom 教师会话勿传——身份已由会话锁定，传错会被拒。" },
          title: { type: "string", description: "课件标题（1-40 字符）：直接用主题名（如「一般过去时 The Past Simple Tense」），勿带「课件/PPT」等文档类型字样" },
          subtitle: { type: "string", description: "副标题（≤60 字符，可选，如适用学段/单元）" },
          theme: { type: "string", enum: ["warm", "ink"], description: "视觉主题（预设锁定，不可自定义颜色）：warm=暖纸金（默认，通用）；ink=冷静蓝灰（语法/学术/高段向）。整份课件统一，勿逐页换" },
          slides: {
            type: "array",
            description: "内容页 3-10 页（封面页自动生成不算配额；典型 5-8 页即可，每页要点 2-5 条为宜）",
            items: {
              type: "object",
              properties: {
                layout: { type: "string", enum: ["bullets", "section", "compare"], description: "版式（可选，缺省按内容推断：带 image=配图页、带 compare=对比页）：bullets=标题+要点列表（默认）；section=章节过渡/金句页（大字居中，bullets 变可选短副句 ≤2 条）；compare=左右两栏对比页（须带 compare 字段）。配图页勿传 layout" },
                heading: { type: "string", description: "页标题（1-30 字符）" },
                bullets: {
                  type: "array",
                  description: "要点 1-6 条（section 版式传 [] 或 ≤2 条短副句；compare 版式传 []——要点放进 compare 两栏；image 版式传 []——整幅图版式不显要点）",
                  items: { type: "string", description: "要点文本（1-80 字符；section/compare 栏内 1-60 字符）" },
                },
                compare: {
                  type: "object",
                  description: "compare 版式两栏内容（如「规则 vs 例外」「正确 vs 常见错误」）；带此字段即对比页",
                  properties: {
                    left: {
                      type: "object",
                      properties: {
                        heading: { type: "string", description: "左栏小标题（1-12 字符）" },
                        bullets: { type: "array", description: "左栏要点 1-4 条", items: { type: "string", description: "要点文本（1-60 字符）" } },
                      },
                      required: ["heading", "bullets"],
                      additionalProperties: false,
                    },
                    right: {
                      type: "object",
                      properties: {
                        heading: { type: "string", description: "右栏小标题（1-12 字符）" },
                        bullets: { type: "array", description: "右栏要点 1-4 条", items: { type: "string", description: "要点文本（1-60 字符）" } },
                      },
                      required: ["heading", "bullets"],
                      additionalProperties: false,
                    },
                  },
                  required: ["left", "right"],
                  additionalProperties: false,
                },
                note: { type: "string", description: "讲稿备注（≤200 字符，可选，进演讲者备注栏不打上幻灯片）。建议结构化：目的：…｜讲解：…｜提问：…（提问互动可选）" },
                image: { type: "string", description: "本页整幅配图的本地路径（可选，≤5MB jpg/png；有配图的页为「标题+整幅图」版式；路径取自素材注记行、media_extract 产物或 image_generate 生成产物）" },
              },
              required: ["heading", "bullets"],
              additionalProperties: false,
            },
          },
          audio_path: { type: "string", description: "封面音频播放器的 mp3 本地路径（可选，≤6MB，通常取 media_extract 产物的 audio_mp3_path；下载后点封面喇叭图标播放）" },
        },
        required: ["title", "slides"],
        additionalProperties: false,
      },
    },
    {
      name: "teacher_tutor_media_extract",
      description: "从教师发来的视频/音频素材中提取课件素材（本地管线：ffmpeg 抽 3×3 画面缩略帧 + whisper 转写文字 + mp3）。返回结构化内容（帧缩略图路径、带时间戳的转写文本、mp3 路径）——不发 MEDIA 行、路径仅供后续工具消费（帧缩略图用 vision_analyze 读、mp3 可作课件封面音频）。素材路径取自消息里的系统注记行（[video '…' saved at: 路径] 形态）。约束：≤15 分钟、常见视频/音频格式；提取约 1-2 分钟。用于教师发来音视频素材要求做课件/整理内容的场景。",
      inputSchema: {
        type: "object",
        properties: {
          wecom_userid: { type: "string", description: "系统/cron 回合必填（目标教师企微 id）；wecom 教师会话勿传——身份已由会话锁定，传错会被拒。" },
          media_path: { type: "string", description: "素材本地路径（必填）：取消息里系统注记行的完整路径，勿自行拼凑" },
          want: { type: "string", enum: ["auto", "transcript_only"], description: "缺省 auto：视频=帧缩略图+转写+mp3、音频=转写+mp3；transcript_only 跳过抽帧（只要文字时更快）" },
        },
        required: ["media_path"],
        additionalProperties: false,
      },
    },
    {
      // Task 3+4（clip-to-teacher-kb）：网页收藏。默认仅暴露 url（Ruling R12 + 2026-12-01 I-4B：
      // 普通教师 lt-tutor profile 硬关手工直入）；仅当 allowManualClip=true（主 profile 配
      // TRAINING__ALLOW_MANUAL_CLIP=1）时暴露可选 title/body。无 force、无 wecom_userid 不变。
      name: "teacher_tutor_web_clip",
      description: allowManualClip
        ? "把老师发来的网页文章链接（微信公众号等）收藏进师训知识库：提取正文生成可检索的原文页并抽取概念实体，结果异步整理（稍后完成，完成后即可检索）。一次只收一条链接；老师一次发多条链接、或要求批量抓取/整站/整专栏入库时必须拒绝，并向老师说明：个人研习用途逐篇收藏可以，批量抓取涉及版权风险不能做（ECE 等外部语料禁止整库摄取是既定红线）。只收公开可读的文章页；提取失败（需登录/已删除/付费墙/验证码墙）时如实告诉老师「这篇提不了正文，可以把正文复制发我」——老师把正文粘贴发来后，把标题与正文全文连同 url 一并传入（title+body 同给＝手工直入模式；微信要求 ≥200、其他站点要求 ≥500 个可见字符）。手工直入的 body 只准是老师原样粘贴的正文，绝不允许自行撰写、扩写或「补全」：工具会先探测链接，能自动提取正文的链接拒收手工正文并回处理指令（届时只传 url 重新调用走自动收藏）；同一链接已收藏过则回 already 指向既有件，手工正文不会覆盖既有抓取页。"
        : "把老师发来的网页文章链接（微信公众号等）收藏进师训知识库：提取正文生成可检索的原文页并抽取概念实体，结果异步整理（稍后完成，完成后即可检索）。一次只收一条链接；老师一次发多条链接、或要求批量抓取/整站/整专栏入库时必须拒绝，并向老师说明：个人研习用途逐篇收藏可以，批量抓取涉及版权风险不能做（ECE 等外部语料禁止整库摄取是既定红线）。只收公开可读的文章页；提取失败（需登录/已删除/付费墙/验证码墙）时如实告诉老师「这篇提不了正文」，并请老师换一篇公开可读的文章链接——本工具不收粘贴正文，不要让老师把正文发来。",
      inputSchema: {
        type: "object",
        properties: allowManualClip
          ? {
            url: { type: "string", description: "文章页完整链接（http/https 开头），一次一条" },
            title: { type: "string", description: "仅手工直入模式：文章标题（与 body 必须同时提供；都不提供则走正常取回）" },
            body: {
              type: "string",
              description: "仅手工直入模式：老师原样粘贴的正文全文（纯文本或 markdown；与 title 必须同时提供；微信链接要求 ≥200、其他站点要求 ≥500 个可见字符；不得由助手自行撰写或改写）",
              maxLength: MANUAL_CLIP_BODY_MAX_CHARS,
            },
          }
          : {
            url: { type: "string", description: "文章页完整链接（http/https 开头），一次一条" },
          },
        required: ["url"],
        additionalProperties: false,
      },
    },
    {
      // T2 视频学习任务（计划 §2.2）：只读不限角色。白名单内但无 wecom_userid 身份
      // 参数，supervisor override 路径天然不触发（身份=会话者；端点鉴权用本进程
      // 持有的 x-training-admin-token，与会话角色无关）。
      name: "teacher_tutor_video_search",
      description: "按关键词检索学习视频库（返回候选数组 [{slug, title, transcript_page_path, duration_s}]，slug 可作 plan_create 的 media target_ref）。只读、不限角色。",
      inputSchema: {
        type: "object",
        properties: {
          q: { type: "string", description: "检索关键词（非空白；匹配视频 slug 或转录页标题）" },
          limit: { type: "number", description: "返回上限（服务端缺省 5，clamp 1..20）" },
        },
        required: ["q"],
        additionalProperties: false,
      },
    },
    {
      // T2 工具级 admin 闸（计划 §2.2）：限 admin 会话，分发层一律先查会话者角色。
      name: "teacher_tutor_roster_search",
      description: "按姓名/企微 id 检索教师名册（返回 [{wecom_userid, display_name}]）。限管理员（admin）会话——非 admin 会话一律被拒。为目标教师建学习任务时，目标教师的 wecom_userid 只准取自本工具的返回，绝不猜测。",
      inputSchema: {
        type: "object",
        properties: {
          q: { type: "string", description: "检索关键词（非空白；匹配显示名或企微 id）" },
          limit: { type: "number", description: "返回上限（服务端缺省 10，clamp 1..50）" },
        },
        required: ["q"],
        additionalProperties: false,
      },
    },
  ]
}

/** record_ask 最小形状检查（2026-09-05）：payload 必须含至少一个 ≥2 字符的字符串
 * 值（任意层级）。真实提问的 payload 形状多样——{"question"} / {"q"} /
 * {"queries":[...]} / {"context":{...}}——共通点是总有一段提问文本；而测试/噪声
 * 形态（{} / {"n": 24}）全是数字或空。递归扫，命中即真。 */
function payloadHasQuestionText(value: unknown): boolean {
  if (typeof value === "string") return value.trim().length >= 2
  if (Array.isArray(value)) return value.some(payloadHasQuestionText)
  if (value && typeof value === "object") {
    return Object.values(value as Record<string, unknown>).some(payloadHasQuestionText)
  }
  return false
}

/** /t/ 链接拼装：PUBLIC_T_BASE（去尾斜杠）+ API 返回的相对 link；绝对 link 直通。 */
export function joinTLink(base: string, link: string): string {
  if (/^https?:\/\//i.test(link)) return link
  return `${base.replace(/\/+$/, "")}${link.startsWith("/") ? link : `/${link}`}`
}

function textResult(text: string): ToolOutput {
  return { content: [{ type: "text", text }] }
}

/**
 * read_file 404 的正常返回文案（isError=false）：应用级"未找到"（模型拼错/引用了
 * 不存在的 path）不是服务故障，抛 MCP 错误会被 Hermes 客户端计入熔断器，3 次即把
 * 整个服务器熔断 ~60s（T8 周报 fire#1 根因）——改为正常返回引导模型优雅纠正。
 */
export function fileNotFoundText(relPath: string): string {
  return `未找到文件：${relPath}（本工具只接受 search 返回的确切 path；请核对后重试或换一个来源）`
}

/**
 * wiki 页读取的渲染：标题行 +（可选）类型/来源行 + 正文截断。sources 是 storage
 * 路径（转写/书章原文）——本工具对它们走 ②回落读，模型要深挖原文时可拿去再读。
 */
export function formatWikiPageRead(relPath: string, page: { title: string; content: string; pageType?: string; sources: unknown[] }): string {
  const heading = page.title || relPath
  const metaParts = [
    page.pageType ? `类型: ${page.pageType}` : null,
    page.sources.length > 0 ? `来源原文: ${page.sources.map((s) => String(s)).join(", ")}` : null,
  ].filter(Boolean)
  const metaLine = metaParts.length > 0 ? `\n${metaParts.join(" | ")}\n` : "\n"
  return `# ${heading}${metaLine}${truncateText(page.content, MAX_TEXT_BYTES)}`
}

/**
 * record_ask 拒绝的正常返回文案（isError=false）：空/无意义 payload 是应用级
 * 输入问题不是服务故障——抛 ToolArgumentError（-32602）会被 Hermes 熔断器计入，
 * 3 次即熔断 ~60s（同 read_file 404 前例，见上），弱模型连续传空 payload 会把
 * 整个服务器熔断成假故障。
 */
export function invalidAskPayloadText(): string {
  return `未记录该提问事件：payload 未含提问文本（需任一字符串值 ≥2 字符，如 {question: "…"}）。请补全 payload 后重试，或跳过记录继续当前任务。`
}

/**
 * 两主管检索工具（video_search / roster_search）端点 404 的正常返回文案
 * （isError=false）：终审 I-1——检索端点 404 是应用级"未就绪/未找到"不是服务
 * 故障，抛 ApiNotFoundError 会进 Hermes 客户端熔断器，3 次即把整个服务器熔断
 * ~60s（同 read_file 404 前例，见上）。转正常文本引导主管稍后再试；不带内部
 * 细节（§1 保密口径）。其余错误形态（5xx/网络）保持抛错上抛照常计熔断。
 */
export function searchUnavailableText(): string {
  return `检索服务暂时不可用，请稍后再试。`
}

/**
 * plan_create 主管 override 目标预查 404 的正常返回文案（isError=false，同
 * invalidAskPayloadText 口径：目标 userid 猜错是应用级输入问题不是服务故障，
 * 抛错会进熔断器，3 次把整个服务器熔断 ~60s——主管流模型试错 userid 时尤其
 * 致命）。文案引导回 roster_search 核实（SKILL §11 第 2 步的机器侧兜底）。
 */
function targetNotInRosterText(wecomUserid: string): string {
  return `未创建学习任务：目标 wecom_userid「${wecomUserid}」不在名册中（查无档案或不在本团队）。`
    + "为防止猜错的 userid 被误建为教师档案，本次调用已拒绝。"
    + "请用 roster_search 重新核实 userid 后再试；若该教师从未开通过，请让教师先在企微里与 bot 对话完成开通。"
}

// ── 网页剪藏（Task 3+4，clip-to-teacher-kb）──

/** 手工直入模式正文长度上限：真实文章正文 3.5k–10k 字符，10 万已远超上界——防误贴超长内容直灌库。 */
const MANUAL_CLIP_BODY_MAX_CHARS = 100_000

/**
 * WebClipError code → 老师可读文案（任务书 B.5 硬契约，T2 实际 code 全集：
 * invalid_url/bad_scheme/ssrf_blocked/too_many_redirects/redirect_downgrade/
 * bad_content_type/too_large/undecodable/empty_content/dns_failed/fetch_failed；
 * 未知 code 走兜底）。取回/提取失败是常态流量（老师发失效链接/付费墙），照
 * record_ask/read_file 前例转正常返回（isError=false）——抛错会进 Hermes 熔断器，
 * 3 次即把整个服务器熔断 ~60s。
 */
const WEB_CLIP_ERROR_TEXT: Record<string, string> = {
  invalid_url: "这个链接格式不对，发一下完整链接（http/https 开头）",
  bad_scheme: "这个链接格式不对，发一下完整链接（http/https 开头）",
  ssrf_blocked: "这个链接我不能安全访问",
  redirect_downgrade: "这个链接我不能安全访问",
  too_many_redirects: "这个链接我不能安全访问",
  dns_failed: "链接访问失败（网络或站点问题），稍后再试",
  fetch_failed: "链接访问失败（网络或站点问题），稍后再试",
  bad_content_type: "这不是可收藏的文章页 / 内容过大",
  too_large: "这不是可收藏的文章页 / 内容过大",
  undecodable: "页面编码异常读不了",
  // empty_content 也兜「内容太短 / 以图片为主」：提取层对这类页同样回 empty_content（首轮评审 R1）
  empty_content: "这篇提不了正文（可能已删除、需登录、付费墙，或内容太短、以图片为主），可以把正文复制发我",
  // 来源闸（2026-12-04 编造入库事故根治②）：只 thrown 自手工直入编排的探针——链接能自动
  // 提取正文时拒收手工 body。这段是给模型的**处理指令**（本工具的返回先到模型手里），所以
  // 拆成「指令」与「可转告老师」两句，别让模型把「url 参数」原样转告（2026-12-05 评审 M-4）。
  fetchable_url:
    "【给助手的处理指令，勿原样转告】这个链接能直接自动抓取正文：请只传 url 重新调用本工具走自动收藏，不要自行撰写或转传正文内容。【可转告老师】这个链接可以直接自动收藏，不用粘贴正文。",
  // 手工通道判重辅助失败（2026-12-05 评审 I-3：fail-closed）——自动通道降级纯路径判重不出此码
  dedupe_unavailable: "暂时无法核对库内是否已有这篇文章，请稍后再试",
}

/** 开启态（手工直入可用）的未知码兜底。 */
const WEB_CLIP_FALLBACK_TEXT = "这篇收藏失败了（未预期的错误 {code}）。请稍后再试，或把文章正文复制发我。"

/**
 * 关闭态（allowManualClip=false，即普通教师的 lt-tutor profile）替换文案：该形态下工具 schema 无
 * title/body、传了也硬拒——叫老师「把正文复制发我」是把他引向一条收不了的通道。只列含粘贴
 * 指引的条目，其余错误码两种形态共用。
 */
const WEB_CLIP_ERROR_TEXT_MANUAL_CLOSED: Record<string, string> = {
  empty_content: "这篇提不了正文（可能已删除、需登录、付费墙，或内容太短、以图片为主），这篇暂时收藏不了，请换一篇公开可读的文章链接",
}
const WEB_CLIP_FALLBACK_TEXT_MANUAL_CLOSED = "这篇收藏失败了（未预期的错误 {code}），请稍后再试"

/** 老师可读文案。`manualAvailable=false` 时把「把正文复制发我」类指引换成关闭态说法。 */
function webClipErrorText(code: string, opts?: { manualAvailable?: boolean }): string {
  const manualAvailable = opts?.manualAvailable === true
  const table = manualAvailable ? WEB_CLIP_ERROR_TEXT : WEB_CLIP_ERROR_TEXT_MANUAL_CLOSED
  const fallback = manualAvailable ? WEB_CLIP_FALLBACK_TEXT : WEB_CLIP_FALLBACK_TEXT_MANUAL_CLOSED
  return (table[code] ?? WEB_CLIP_ERROR_TEXT[code] ?? fallback).replace("{code}", code)
}

/** 回执里「谁收藏过」的码点上限：clipped_by 取自库内既有页的 frontmatter，不是本工具独占写入。 */
const REPLY_WHO_MAX_CHARS = 40

/**
 * 回执层字段收口（首轮评审 R1-M5）：过同款清洗、折叠空白，再按码点截断。非字符串与清洗后
 * 为空一律当缺省——注入口/旁路传来的脏值不抛 TypeError（抛错会进熔断）。
 */
function cleanReplyField(value: unknown, maxChars: number): string | undefined {
  if (typeof value !== "string") return undefined
  const chars = Array.from(sanitizeClipTitle(value))
  const out = chars.slice(0, maxChars).join("").trim()
  return out === "" ? undefined : out
}

/**
 * 成功回执文案（任务书 B.6 回复物料，SKILL 口径引用 reply 字段转告老师）：
 * created→已收藏+异步整理提示；already→共享库语境必须带收藏人（M5），prev 缺落
 * （异常页无 frontmatter）时优雅降级为「此前」不输出 undefined。
 * 回执防御（W3-I1）：reply 由模型原样转告老师，而 title 出自网页作者——生产链
 * extractArticle 已清洗，此处再做同款（幂等），注入口/旁路传来的脏 title 也进不了回执。
 * prev 两字段同理（取自库内页的 frontmatter）；日期只认真实可发的 YYYY-MM-DD 开头
 * （世纪/月/日都在合法域内，`1234-56-78` 这类不进教师可见回执），认不出按缺省。
 */
function clipReplyText(o: ClipOutcome): string {
  const title = cleanReplyField(o.title, MAX_CLIP_TITLE_CHARS) ?? "clip"
  if (o.status === "created") {
    return `已收藏《${title}》，稍后整理完成后即可检索`
  }
  const who = cleanReplyField(o.prevClippedBy, REPLY_WHO_MAX_CHARS)
  const date = /^(19|20)\d{2}-(?:0[1-9]|1[0-2])-(?:0[1-9]|[12]\d|3[01])/.exec(
    cleanReplyField(o.prevClippedAt, MAX_CLIP_TITLE_CHARS) ?? "",
  )
  return `${who !== undefined ? `${who} ` : ""}${date !== null ? `已于 ${date[0]} ` : "此前"}收藏过《${title}》，已顺手再补一次整理`
}

/**
 * 组装 web-clip 的 io.api 面（任务书 B.2：io 注入走 training 凭证链，勿 env 直读）。
 * src-server 的 files/page/ingest 端点全部要求项目成员 Bearer（require_auth），故以
 * 教师 access token 构造持有 token 的 client——baseUrl/fetchImpl 与 index.ts 顶层
 * client 同源同缺省（构造期 env 解析，token 唯一差异），六方法与 ClipApiLike 对齐。
 * 导出仅供测试做「生产装配 + 假传输层」冒烟（2026-12-05 评审 I-4：编排测试全注入 fake，
 * 真实 client 方法的响应形状只有这条装配路径照得到）。
 * **embedPage 为 no-op**：src-server 无独立 pages/embed 端点（桌面 api_server 专属
 * 路由，src-server 路由表无此项）——页写入时服务端已顺带维护向量（routes/pages.rs
 * create_page/update_page 的非致命嵌入块，transcriber 同款零 embed 调用），直调会在
 * 首次收藏时以 405 打断编排（写入成功、enqueue 未达）。
 */
export function clipApiFace(token: string): ClipApiLike {
  const client = new LlmWikiApiClient({ token })
  return {
    getPage: (path, projectId) => client.getPage(path, projectId),
    writeSource: (path, contents, projectId) => client.writeSource(path, contents, projectId),
    upsertPage: (path, md, frontmatter, projectId) => client.upsertPage(path, md, frontmatter, projectId),
    embedPage: async () => null,
    createIngestJob: (sourcePaths, projectId) => client.createIngestJob(sourcePaths, projectId),
    listClipsDir: (projectId) => client.listClipsDir(projectId),
  }
}

/** 手工来源闸探针的取回选项（独立导出，测试钉预算本身——2026-12-05 复查 Minor-3）。 */
export function manualProbeOptions(): { totalBudgetMs: number } {
  return { totalBudgetMs: MANUAL_PROBE_BUDGET_MS }
}

/**
 * 手工来源闸探针专用取回：独立短预算（2026-12-05 评审 M-3），与自动通道 fetchHtml 的常规 60s
 * 预算区分。guards 参数是测试注入接缝（缺省 fetchWithGuards）——钉「探针预算确实经
 * manualProbeOptions() 传入 fetchWithGuards」这一跳（2026-12-05 复查披露项清账）。
 */
export function manualProbeHtml(target: string, guards: typeof fetchWithGuards = fetchWithGuards): Promise<FetchGuardResult> {
  return guards(target, manualProbeOptions())
}

/**
 * 手工直入的缺省 io 装配（生产缺省 = createSrcServerHandlers 的 runManual 缺省；导出仅供测试
 * 钉「probeHtml 必须被注入且接 manualProbeHtml」的装配事实——2026-12-05 复查 Minor-3：原先
 * 探针装配是 handler 内联对象字面量，删掉 probeHtml 注入行套件仍绿，盲区在此闭合）。
 */
export function defaultManualClipIo(projectId: string, token: string): WebClipIo {
  return {
    projectId,
    fetchHtml: (target: string) => fetchWithGuards(target),
    probeHtml: manualProbeHtml,
    api: clipApiFace(token),
    now: () => new Date().toISOString(),
  }
}

function jsonResult(value: unknown): ToolOutput {
  return textResult(JSON.stringify(value, null, 2))
}

/**
 * 工具返回值追加 identity_source（content 数组追加一块 text，文本 `identity_source: "user"`）。
 * 其余形状不变：原 content[0] 逐字节保留（JSON 载荷可照常解析；文本工具原文不动），
 * 顶层数组载荷（plan_list）也无需改形状。客户端按 MCP 惯例拼接 text 块即对模型可见。
 * T2：supervisor override 的调用如实标 "supervisor"（controller Ruling，审计可辨）；
 * 无 identitySource 的既有判定回落 mode（行为与旧版逐字节等价）。
 */
function withIdentitySource(result: ToolOutput, ident: ResolvedIdentity): ToolOutput {
  const source = ident.identitySource ?? ident.mode
  return {
    content: [...result.content, { type: "text" as const, text: `identity_source: ${JSON.stringify(source)}` }],
  }
}

/**
 * 案 B pending 提示（计划 §2.5）：返回尾部附 active 计划计数提示（教师回合模型可
 * 顺带告知；SKILL 侧指引由 T3 落）。数据取自既有 plan 查询的列表行（plan 字段
 * flatten + items:{total,viewed,watched,completed}），不加新端点；行形状意外 →
 * 不附（尽力而为，提示绝不倒打主负载）；0 个 active → 不附（零值噪音）。
 */
function pendingHintText(plans: unknown[]): string | undefined {
  let active = 0
  let incomplete = 0
  for (const row of plans) {
    if (!row || typeof row !== "object" || Array.isArray(row)) return undefined
    const plan = row as Record<string, unknown>
    if (plan.status !== "active") continue
    const items = plan.items
    if (!items || typeof items !== "object" || Array.isArray(items)) return undefined
    const total = (items as Record<string, unknown>).total
    const completed = (items as Record<string, unknown>).completed
    if (typeof total !== "number" || typeof completed !== "number") return undefined
    active += 1
    incomplete += Math.max(0, total - completed)
  }
  if (active === 0) return undefined
  return `pending_hint: 有 ${active} 个 active 学习计划（${incomplete} 项未完成）`
}

function withPendingHint(result: ToolOutput, plans: unknown[]): ToolOutput {
  const hint = pendingHintText(plans)
  if (hint === undefined) return result
  return { content: [...result.content, { type: "text" as const, text: hint }] }
}

function stringArg(value: unknown, name: string): string {
  if (typeof value !== "string" || value.trim() === "") {
    throw new ToolArgumentError(`${name} is required`)
  }
  return value
}

function optionalStringArg(value: unknown, name: string): string | undefined {
  if (value === undefined) return undefined
  if (typeof value !== "string") throw new ToolArgumentError(`${name} must be a string`)
  return value
}

function optionalNumberArg(value: unknown, name: string): number | undefined {
  if (value === undefined) return undefined
  if (typeof value !== "number" || !Number.isFinite(value)) {
    throw new ToolArgumentError(`${name} must be a number`)
  }
  return value
}

function optionalStringArrayArg(value: unknown, name: string): string[] | undefined {
  if (value === undefined) return undefined
  if (!Array.isArray(value) || value.some((item) => typeof item !== "string")) {
    throw new ToolArgumentError(`${name} must be an array of strings`)
  }
  return value as string[]
}

function requiredArrayArg(value: unknown, name: string): unknown[] {
  if (!Array.isArray(value)) throw new ToolArgumentError(`${name} is required (array)`)
  return value
}

/** 取 token 并执行 fn；API 401 → invalidate 后强制重取一次再重试。 */
async function callWithAccess<T>(
  deps: SrcServerHandlerDeps,
  wecomUserid: string,
  fn: (token: string) => Promise<T>,
): Promise<T> {
  let token = await deps.store.getAccess(wecomUserid)
  try {
    return await fn(token)
  } catch (err) {
    if (err instanceof Error && /LLM Wiki API 401/.test(err.message)) {
      deps.store.invalidate(wecomUserid)
      token = await deps.store.getAccess(wecomUserid)
      return await fn(token)
    }
    throw err
  }
}

// ── 分发层身份包装（T2 主管越权门，计划 §2.1/§2.2；同步纯判定全在 identity.ts）──

/** 会话者角色查询三臂判定（评审 I3 fail-closed + 复审 Minor-2）：
 * - admin：role ∈ {admin, owner}（controller Ruling：与 src-server role_meets Admin 级对齐）；
 * - non-admin：role=member，或 member-role 404（查无此人/非本 team 成员——走非 admin
 *   语义，不进「查询失败」臂）；
 * - unavailable：网络失败/非 2xx/超时/token 缺失（文案单独成臂，运维可辨）。 */
type RoleVerdict = { kind: "admin" } | { kind: "non-admin" } | { kind: "unavailable" }

function supervisionUnavailableError(toolName: string): IdentityMismatchError {
  return new IdentityMismatchError(
    `${toolName}: supervisor identity check temporarily unavailable (member-role query failed) `
    + "— refusing call fail-closed (distinct from a normal identity mismatch)",
  )
}

async function queryCallerRole(deps: SrcServerHandlerDeps, meta: MetaLike | undefined): Promise<RoleVerdict> {
  try {
    const { role } = await deps.client.memberRole(sessionWecomUserid(meta), deps.store.getAdminToken())
    return role === "admin" || role === "owner" ? { kind: "admin" } : { kind: "non-admin" }
  } catch (err) {
    // 404 = 会话者非本 team 成员 → 视同非 admin（ApiNotFoundError 由 client 统一抛）
    if (err instanceof ApiNotFoundError) return { kind: "non-admin" }
    return { kind: "unavailable" }
  }
}

/**
 * plan_create 主管 override 前的目标预查（终审 Rec-2 合并后跟进）：plan_create 是
 * 唯一带 bind 写副作用的工具——猜错的 userid 会被服务端自动建脏档案（roster 污染/
 * 计划误投，G7 已知残面）。member-role 404（查无档案或不在本 team，两形态不区分是
 * 防探测口径）→ "missing"；网络失败/非 2xx 非 404/token 缺失 → "unavailable"
 * （与 queryCallerRole 同款三臂 fail-closed）。只看存在性不看角色值。
 */
async function queryTargetRole(
  deps: SrcServerHandlerDeps,
  wecomUserid: string,
): Promise<"ok" | "missing" | "unavailable"> {
  try {
    await deps.client.memberRole(wecomUserid, deps.store.getAdminToken())
    return "ok"
  } catch (err) {
    if (err instanceof ApiNotFoundError) return "missing"
    return "unavailable"
  }
}

/** roster_search 工具级 admin 闸（§2.2：低频主管专用，一律先查会话者角色，不受
 * 决策②「仅 mismatch 才查」约束）。非 admin（含 404/unavailable 臂）按
 * IdentityMismatch 照拒；非 wecom 会话（系统/cron 可信通道）不适用会话闸，
 * 落回显式 wecom_userid 的既有判定。 */
async function resolveRosterSearchIdentity(
  deps: SrcServerHandlerDeps,
  meta: MetaLike | undefined,
  argsWecomUserid: string | undefined,
): Promise<ResolvedIdentity> {
  if (hasWecomSessionIdentity(meta)) {
    const verdict = await queryCallerRole(deps, meta)
    if (verdict.kind === "unavailable") throw supervisionUnavailableError(ROSTER_SEARCH_TOOL)
    if (verdict.kind !== "admin") {
      throw new IdentityMismatchError(
        `${ROSTER_SEARCH_TOOL} is admin-gated: refusing call for non-admin wecom session `
        + `"${sessionWecomUserid(meta)}" (roster exposure is restricted to admin/owner callers)`,
      )
    }
  }
  return resolveIdentity(meta, argsWecomUserid)
}

/**
 * 全部 handler 统一身份入口（取代各 handler 第一行的裸 resolveIdentity）：
 * - roster_search → 工具级 admin 闸（见上）；
 * - 白名单工具 + wecom 会话身份 ≠ args wecom_userid（仅此冲突路径，决策②）→
 *   先查会话者角色，再交 resolveIdentityWithSupervision 判定（admin/owner →
 *   代目标教师执行；非 admin / 404 / 查询失败三臂全部照拒）；
 * - 其余（非白名单工具、无身份冲突、系统模式）→ resolveIdentity 现行为直查，
 *   零额外网络调用，既有行为逐字节等价。
 */
async function resolveIdentityForTool(
  deps: SrcServerHandlerDeps,
  toolName: string,
  meta: MetaLike | undefined,
  args: Record<string, unknown>,
): Promise<ResolvedIdentity> {
  const argsWecomUserid = optionalStringArg(args.wecom_userid, "wecom_userid")
  if (toolName === ROSTER_SEARCH_TOOL) {
    return resolveRosterSearchIdentity(deps, meta, argsWecomUserid)
  }
  try {
    return resolveIdentity(meta, argsWecomUserid)
  } catch (err) {
    if (!(err instanceof IdentityMismatchError) || !SUPERVISION_TOOLS.includes(toolName)) {
      throw err
    }
    const verdict = await queryCallerRole(deps, meta)
    if (verdict.kind === "unavailable") throw supervisionUnavailableError(toolName)
    return resolveIdentityWithSupervision(meta, argsWecomUserid, {
      toolName,
      isCallerAdmin: verdict.kind === "admin",
    })
  }
}

export function createSrcServerHandlers(deps: SrcServerHandlerDeps): Map<string, SrcToolHandler> {
  const handlers = new Map<string, SrcToolHandler>()

  handlers.set("llm_wiki_search", async (args, meta) => {
    const ident = await resolveIdentityForTool(deps, "llm_wiki_search", meta, args)
    const query = stringArg(args.query, "query")
    const limit = optionalNumberArg(args.limit, "limit")
    // rerank=false：教师会话每回合 3-5 次搜索，LLM 精排 ~6s/次的延迟税不可接受，
    // 固定 opt-out 回落 RRF 序（web UI / deep research 不受影响）。恢复质量删此行。
    // limit 缺省 5：对齐旧精排路径的 rerank_final_k=5——不钉死则 opt-out 返回
    // DEFAULT_RESULTS=20，上下文膨胀 ~4 倍部分抵消延迟收益（评审 M1）。
    const search = await callWithAccess(deps, ident.wecomUserid, (token) =>
      deps.client.searchSrc(deps.getProjectId(), query, { limit: limit ?? 5, rerank: false, token }))
    return withIdentitySource(textResult(formatSearchResults(query, search)), ident)
  })

  handlers.set("llm_wiki_read_file", async (args, meta) => {
    const ident = await resolveIdentityForTool(deps, "llm_wiki_read_file", meta, args)
    const relPath = stringArg(args.path, "path")
    // ① 先查 wiki 页（DB）：search 返回的 path 是 wiki_pages 空间的（concepts/…、
    //    transcripts/…），storage 里没有对应文件——旧实现直读 storage 对页路径恒 404，
    //    教师回合每次 read_file 都被「未找到」拒绝（2026-09-11 根修）。
    try {
      const page = await callWithAccess(deps, ident.wecomUserid, (token) =>
        deps.client.readPageSrc(deps.getProjectId(), relPath, { token }))
      return withIdentitySource(textResult(formatWikiPageRead(relPath, page)), ident)
    } catch (err) {
      if (!(err instanceof ApiNotFoundError)) throw err
    }
    // ② 页未命中 → 回落 storage 源文件读（sources/…、raw/sources/…，页 sources 列出的转写/书章原文）。
    try {
      const { path: filePath, content } = await callWithAccess(deps, ident.wecomUserid, (token) =>
        deps.client.readFileSrc(deps.getProjectId(), relPath, { token }))
      return withIdentitySource(
        textResult(`# ${filePath}\n\n${truncateText(content, MAX_TEXT_BYTES)}`),
        ident,
      )
    } catch (err) {
      // 404 = 应用级"未找到" → 正常返回（isError=false），熔断器不被触发；
      // 其他错误形态（5xx/网络）保持抛错上抛。
      if (err instanceof ApiNotFoundError) {
        return withIdentitySource(textResult(fileNotFoundText(relPath)), ident)
      }
      throw err
    }
  })

  handlers.set("teacher_tutor_profile_get", async (args, meta) => {
    const ident = await resolveIdentityForTool(deps, "teacher_tutor_profile_get", meta, args)
    const profile = await callWithAccess(deps, ident.wecomUserid, (token) =>
      deps.client.trainingProfileGet(token))
    // 案 B pending 提示（计划 §2.5）：档案建立成功才附（404 分支自然不带——直接抛错）；
    // 提示取数尽力而为，失败不倒打主负载。
    let plans: unknown[] = []
    try {
      plans = await callWithAccess(deps, ident.wecomUserid, (token) =>
        deps.client.trainingPlanList(token))
    } catch {
      // 取不到计划计数就不附提示
    }
    return withIdentitySource(withPendingHint(jsonResult(profile), plans), ident)
  })

  handlers.set("teacher_tutor_profile_put", async (args, meta) => {
    const ident = await resolveIdentityForTool(deps, "teacher_tutor_profile_put", meta, args)
    const body: Record<string, unknown> = {}
    const display_name = optionalStringArg(args.display_name, "display_name")
    const subject = optionalStringArg(args.subject, "subject")
    const grade_levels = optionalStringArrayArg(args.grade_levels, "grade_levels")
    const goals = optionalStringArrayArg(args.goals, "goals")
    const interests = optionalStringArrayArg(args.interests, "interests")
    const onboarding_state = optionalStringArg(args.onboarding_state, "onboarding_state")
    if (display_name !== undefined) body.display_name = display_name
    if (subject !== undefined) body.subject = subject
    if (grade_levels !== undefined) body.grade_levels = grade_levels
    if (goals !== undefined) body.goals = goals
    if (interests !== undefined) body.interests = interests
    if (onboarding_state !== undefined) body.onboarding_state = onboarding_state
    if (Object.keys(body).length === 0) {
      throw new ToolArgumentError("at least one profile field is required")
    }
    return withIdentitySource(jsonResult(await callWithAccess(deps, ident.wecomUserid, (token) =>
      deps.client.trainingProfilePut(token, body))), ident)
  })

  handlers.set("teacher_tutor_record_ask", async (args, meta) => {
    const ident = await resolveIdentityForTool(deps, "teacher_tutor_record_ask", meta, args)
    const payload = args.payload !== undefined ? args.payload : {}
    if (!payloadHasQuestionText(payload)) {
      // 拒绝走正常返回而非 -32602（跟进修 A）：应用级输入问题不进熔断器
      return withIdentitySource(textResult(invalidAskPayloadText()), ident)
    }
    return withIdentitySource(jsonResult(await callWithAccess(deps, ident.wecomUserid, (token) =>
      deps.client.trainingEventAsk(token, payload))), ident)
  })

  handlers.set("teacher_tutor_plan_create", async (args, meta) => {
    const ident = await resolveIdentityForTool(deps, "teacher_tutor_plan_create", meta, args)
    // 主管 override 目标预查（终审 Rec-2）：仅 supervisor 路径预查目标存在性——
    // user 模式（会话身份自带存在性）与 system 模式（cron/运维可信通道）零额外
    // 往返。404 → 正常文本拒（防熔断，见 targetNotInRosterText）；查询失败 →
    // 同 queryCallerRole 臂 fail-closed 抛错。
    if (ident.identitySource === "supervisor") {
      const target = await queryTargetRole(deps, ident.wecomUserid)
      if (target === "missing") {
        return withIdentitySource(textResult(targetNotInRosterText(ident.wecomUserid)), ident)
      }
      if (target === "unavailable") throw supervisionUnavailableError("teacher_tutor_plan_create")
    }
    const body: Record<string, unknown> = {
      title: stringArg(args.title, "title"),
      origin: stringArg(args.origin, "origin"),
      items: requiredArrayArg(args.items, "items").map((item) => {
        if (!item || typeof item !== "object" || Array.isArray(item)) {
          throw new ToolArgumentError("items must be an array of objects")
        }
        const entry = item as Record<string, unknown>
        const timecode_start_s = optionalNumberArg(entry.timecode_start_s, "items.timecode_start_s")
        const timecode_end_s = optionalNumberArg(entry.timecode_end_s, "items.timecode_end_s")
        const out: Record<string, unknown> = {
          kind: stringArg(entry.kind, "items.kind"),
          target_ref: stringArg(entry.target_ref, "items.target_ref"),
          label: stringArg(entry.label, "items.label"),
        }
        if (timecode_start_s !== undefined) out.timecode_start_s = timecode_start_s
        if (timecode_end_s !== undefined) out.timecode_end_s = timecode_end_s
        return out
      }),
    }
    const reason = optionalStringArg(args.reason, "reason")
    const period_key = optionalStringArg(args.period_key, "period_key")
    if (reason !== undefined) body.reason = reason
    if (period_key !== undefined) body.period_key = period_key

    const response = await callWithAccess(deps, ident.wecomUserid, (token) =>
      deps.client.trainingPlanCreate(token, body))
    // link 升级为完整 URL（PUBLIC_T_BASE + /t/<token>）
    if (typeof response.link === "string" && response.link !== "") {
      response.link = joinTLink(deps.getPublicTBase(), response.link)
    }
    return withIdentitySource(jsonResult(response), ident)
  })

  handlers.set("teacher_tutor_plan_list", async (args, meta) => {
    const ident = await resolveIdentityForTool(deps, "teacher_tutor_plan_list", meta, args)
    const status = optionalStringArg(args.status, "status")
    const plans = await callWithAccess(deps, ident.wecomUserid, (token) =>
      deps.client.trainingPlanList(token, status))
    // 案 B pending 提示（计划 §2.5）：计数取自本次返回的列表行（status=archived 时
    // active 计数为 0 → 自然不附提示）。
    return withIdentitySource(withPendingHint(jsonResult(plans), plans), ident)
  })

  handlers.set("teacher_tutor_item_complete", async (args, meta) => {
    const ident = await resolveIdentityForTool(deps, "teacher_tutor_item_complete", meta, args)
    const itemId = optionalNumberArg(args.item_id, "item_id")
    if (itemId === undefined) throw new ToolArgumentError("item_id is required")
    return withIdentitySource(jsonResult(await callWithAccess(deps, ident.wecomUserid, (token) =>
      deps.client.trainingItemComplete(token, itemId))), ident)
  })

  handlers.set("teacher_tutor_plan_link", async (args, meta) => {
    const ident = await resolveIdentityForTool(deps, "teacher_tutor_plan_link", meta, args)
    const planId = optionalNumberArg(args.plan_id, "plan_id")
    if (planId === undefined) throw new ToolArgumentError("plan_id is required")
    const response = await callWithAccess(deps, ident.wecomUserid, (token) =>
      deps.client.trainingPlanLink(token, planId))
    // link 空值守卫（评审 #4）：与 plan_create 同形状校验——服务端未回 link
    // （响应形状意外/网关截断）时抛清晰错误，绝不把裸 base URL 当可用链接发给 LLM。
    if (typeof response.link !== "string" || response.link === "") {
      throw new Error(
        `teacher_tutor_plan_link: server returned no link for plan ${planId} (got ${JSON.stringify(response)})`,
      )
    }
    return withIdentitySource(jsonResult({ link: joinTLink(deps.getPublicTBase(), response.link) }), ident)
  })

  handlers.set("teacher_tutor_progress", async (args, meta) => {
    const ident = await resolveIdentityForTool(deps, "teacher_tutor_progress", meta, args)
    return withIdentitySource(jsonResult(await callWithAccess(deps, ident.wecomUserid, (token) =>
      deps.client.trainingProgress(token))), ident)
  })

  handlers.set("teacher_tutor_listening_audio", async (args, meta) => {
    const ident = await resolveIdentityForTool(deps, "teacher_tutor_listening_audio", meta, args)
    const rawDialogue = requiredArrayArg(args.dialogue, "dialogue")
    const lines: DialogueLine[] = rawDialogue.map((item, i) => {
      if (!item || typeof item !== "object" || Array.isArray(item)) {
        throw new ToolArgumentError(`dialogue[${i}] must be an object`)
      }
      const entry = item as Record<string, unknown>
      const text = stringArg(entry.text, `dialogue[${i}].text`)
      const speaker = entry.speaker
      if (speaker !== undefined && speaker !== null && speaker !== "A" && speaker !== "B") {
        throw new ToolArgumentError(`dialogue[${i}].speaker must be "A", "B" or omitted`)
      }
      return { speaker: (speaker as "A" | "B") ?? null, text }
    })
    // 量级超限走正常文本引导（应用级输入问题不进熔断器，同 record_ask 前例）。
    if (lines.length > LISTENING_MAX_LINES) {
      return withIdentitySource(textResult(
        `未生成音频：对话 ${lines.length} 行超过上限 ${LISTENING_MAX_LINES} 行。请分段生成（每段 ≤${LISTENING_MAX_LINES} 行），或与教师确认精简后再合成。`), ident)
    }
    const totalChars = lines.reduce((n, line) => n + line.text.length, 0)
    if (totalChars > LISTENING_MAX_TOTAL_CHARS) {
      return withIdentitySource(textResult(
        `未生成音频：对话总字符 ${totalChars} 超过上限 ${LISTENING_MAX_TOTAL_CHARS}。请分段生成，或与教师确认精简后再合成。`), ident)
    }
    const overlongIndex = lines.findIndex((line) => line.text.length > LISTENING_MAX_LINE_CHARS)
    if (overlongIndex >= 0) {
      return withIdentitySource(textResult(
        `未生成音频：第 ${overlongIndex + 1} 行超过单行上限 ${LISTENING_MAX_LINE_CHARS} 字符。请把该行拆成多行（同一说话人可连续多行）后再合成。`), ident)
    }
    const speed = optionalNumberArg(args.speed, "speed") ?? 1.0
    if (speed < 0.5 || speed > 1.5) {
      return withIdentitySource(textResult(
        `未生成音频：speed ${speed} 超出范围 0.5-1.5（慢速听力版用 0.85）。请调整后重试。`), ident)
    }
    const title = optionalStringArg(args.title, "title")

    const synth = deps.synthesize ?? synthesizeListeningAudio
    const result = await synth(lines, { speed, title })
    if (!result.ok || !result.path) {
      return withIdentitySource(textResult(
        `听力音频生成失败：${result.error ?? "未知错误"}。请向教师说明并稍后重试，或先以文字材料继续答疑。`), ident)
    }
    return withIdentitySource(textResult([
      `听力音频已生成（引擎 ${result.engine}；${result.note ?? ""}；共 ${lines.length} 行；语速 ${speed}）。`,
      `MEDIA:${result.path}`,
      `给教师的最终回复必须原样保留上面 MEDIA: 开头那一行，音频才能送达。`,
    ].join("\n")), ident)
  })

  handlers.set("teacher_tutor_mindmap", async (args, meta) => {
    const ident = await resolveIdentityForTool(deps, "teacher_tutor_mindmap", meta, args)
    let outline: MindmapOutline
    try {
      outline = normalizeOutline({ title: args.title, root: args.root })
    } catch (err) {
      // 形状错误对齐 listening 先例走 ToolArgumentError（模型可自纠；schema 已约束、罕见）。
      if (err instanceof OutlineFormatError) throw new ToolArgumentError(err.message)
      throw err
    }
    // 量级超限走正常文本引导（应用级输入问题不进熔断器，同 listening 前例）。
    const capError = outlineCapsError(outline)
    if (capError) {
      return withIdentitySource(textResult(
        `未生成导图：${capError}。请拆成多张（按章节），或与教师确认精简后再生成。`), ident)
    }
    // v2 自动链：markmap（Chrome 截图）首选，失败回落 graphviz；deps.renderMindmap
    // 仍为测试注入点（注入则完全绕过自动链，既有测试语义不变）。
    const render = deps.renderMindmap ?? ((outline: MindmapOutline) => renderMindmapAuto(outline))
    const result = await render(outline)
    if (!result.ok || !result.path) {
      return withIdentitySource(textResult(
        `思维导图生成失败：${result.error ?? "未知错误"}。可先给教师文字版大纲（层级列表），或稍后重试。`), ident)
    }
    return withIdentitySource(textResult([
      // M3'（2026-09-10 评审）：引擎名不进教师可见摘要——SKILL §1「呈现结果而非过程」。
      `思维导图已生成（${result.nodes} 个节点 / ${result.depth} 层）。`,
      `MEDIA:${result.path}`,
      `给教师的最终回复必须原样保留上面 MEDIA: 开头那一行，图片才能送达。`,
    ].join("\n")), ident)
  })

  handlers.set("teacher_tutor_worksheet", async (args, meta) => {
    const ident = await resolveIdentityForTool(deps, "teacher_tutor_worksheet", meta, args)
    let doc: WorksheetDoc
    try {
      doc = normalizeWorksheet({
        title: args.title,
        subtitle: args.subtitle,
        theme: args.theme,
        footer: args.footer,
        sections: args.sections,
      })
    } catch (err) {
      // 形状错误对齐 mindmap/listening 先例走 ToolArgumentError（schema 已约束、罕见）。
      if (err instanceof WorksheetFormatError) throw new ToolArgumentError(err.message)
      throw err
    }
    // 量级超限走正常文本引导（应用级输入问题不进熔断器，同 mindmap 前例）。
    const capError = worksheetCapsError(doc)
    if (capError) {
      return withIdentitySource(textResult(
        `未生成学案：${capError}。请精简内容或与教师确认后拆成多张。`), ident)
    }
    const render = deps.renderWorksheet ?? renderWorksheet
    const result = await render(doc)
    if (!result.ok || !result.path) {
      return withIdentitySource(textResult(
        `学案海报生成失败：${result.error ?? "未知错误"}。环境性故障请勿反复重试——可先给教师文字版学案（按板块层级列出），图片稍后再生成。`), ident)
    }
    return withIdentitySource(textResult([
      // M3'/I-6：引擎名不进教师可见摘要——SKILL §1「呈现结果而非过程」。
      `学案海报已生成（${result.sections} 个板块 / ${result.blocks} 个内容块）。`,
      `MEDIA:${result.path}`,
      `给教师的最终回复必须原样保留上面 MEDIA: 开头那一行，图片才能送达。`,
    ].join("\n")), ident)
  })

  handlers.set("teacher_tutor_pptx", async (args, meta) => {
    const ident = await resolveIdentityForTool(deps, "teacher_tutor_pptx", meta, args)
    let doc: PptxDoc
    try {
      doc = normalizePptx({
        title: args.title,
        subtitle: args.subtitle,
        theme: args.theme,
        slides: args.slides,
        audio_path: args.audio_path,
      })
    } catch (err) {
      // 形状错误对齐 worksheet 先例走 ToolArgumentError（schema 已约束、罕见）。
      if (err instanceof PptxFormatError) throw new ToolArgumentError(err.message)
      throw err
    }
    // 量级超限与路径越界走正常文本引导（实施评审 C1：image/audio_path 是模型转写
    // 自由串，越界进熔断器即 3 次假故障整服务器——同 media_path 文本通道）。
    const capError = pptxCapsError(doc, { isAllowedPath: isAllowedMediaPath })
    if (capError) {
      return withIdentitySource(textResult(
        `未生成课件：${capError}。请精简内容或与教师确认后拆成两份。`), ident)
    }
    const render = deps.renderPptx ?? renderPptx
    const result = await render(doc)
    if (!result.ok || !result.path) {
      return withIdentitySource(textResult(
        `课件生成失败：${result.error ?? "未知错误"}。环境性故障请勿反复重试——可先给教师文字版课件大纲（逐页标题+要点），文件稍后再生成。`), ident)
    }
    // v2：嵌入状态如实呈现（配图/音频），无引擎字样（M-3'/I-6 先例）；
    // 降级（渲染后实测超投递帽，计划 §八兜底）同样如实声明。
    const degradedNote = result.degraded ? "；嵌入素材过大已自动降级为纯文字版，如需配图/音频请压缩素材后重试" : ""
    const embedNote = [
      result.images ? `含 ${result.images} 张配图` : "",
      result.hasAudio ? "含封面音频" : "",
    ].filter(Boolean).join("、")
    return withIdentitySource(textResult([
      `课件已生成（${result.slides! + 1} 页，含封面${embedNote ? "，" + embedNote : ""}）。${degradedNote}`,
      `MEDIA:${result.path}`,
      `给教师的最终回复必须原样保留上面 MEDIA: 开头那一行，文件才会送达。`,
    ].join("\n")), ident)
  })

  handlers.set("teacher_tutor_media_extract", async (args, meta) => {
    const ident = await resolveIdentityForTool(deps, "teacher_tutor_media_extract", meta, args)
    // 全失败面正常文本（计划评审 C3：media_path 由模型转写注记行、抄错 3 次即熔断
    // 整服务器——勿抛 ToolArgumentError）；成功载荷保留绝对路径（agent 后续消费）。
    const extract = deps.mediaExtract ?? extractMedia
    const result = await extract({ media_path: args.media_path, want: args.want })
    if (!result.ok) {
      return withIdentitySource(textResult(
        `未能提取素材：${result.error ?? "未知错误"}`), ident)
    }
    const parts = [`素材提取完成（${result.kind === "video" ? "视频" : "音频"}，${result.duration_s ?? "?"} 秒）。`]
    if (result.sheet_path) {
      parts.push(`画面缩略图已生成：${result.sheet_path}`, "请用 vision_analyze 读取该缩略图了解画面内容，再据此构造课件。")
    }
    if (result.transcript && result.transcript.length > 0) {
      const lines = result.transcript.map(s => `[${Math.floor(s.start_s / 60)}:${String(Math.round(s.start_s % 60)).padStart(2, "0")}] ${s.text}`)
      parts.push(`转写文本（${lines.length} 段）：`, ...lines)
      if (result.transcript_truncated) {
        parts.push("（转写较长已截断——素材重点如在后半段，请让老师截取片段后重新提取）")
      }
    } else if (result.kind === "audio" || !result.sheet_path) {
      parts.push("未识别到有效语音内容。")
    }
    if (result.audio_mp3_path) {
      parts.push(`音频文件已备：${result.audio_mp3_path}（可作为课件封面音频，构造时传入 teacher_tutor_pptx 的 audio_path）`)
    }
    return withIdentitySource(textResult(parts.join("\n")), ident)
  })

  // ── 网页剪藏（Task 3+4）：teacher_tutor_web_clip ──

  handlers.set("teacher_tutor_web_clip", async (args, meta) => {
    const ident = await resolveIdentityForTool(deps, "teacher_tutor_web_clip", meta, args)
    const url = stringArg(args.url, "url").trim()
    // 手工直入模式（2026-11-29 A 案；2026-12-01 I-4B 加硬开关）：未开放时收到 title/body
    // 一律硬拒（零触达编排层）；开放后 title+body 同给 → 来源闸探针后入库，只给其一拒收。
    const allowManual = deps.allowManualClip === true
    const hasManualArg = args.title !== undefined || args.body !== undefined
    const manualTitle = typeof args.title === "string" ? args.title.trim() : ""
    const manualBody = typeof args.body === "string" ? args.body : ""
    const manual = manualTitle !== "" || manualBody.trim() !== ""
    if (!allowManual && (hasManualArg || manual)) {
      return withIdentitySource(
        textResult("当前会话未开放手工正文直入功能，仅支持传入公开文章链接自动收藏。"),
        ident,
      )
    }
    if (manual && (manualTitle === "" || manualBody.trim() === "")) {
      return withIdentitySource(
        textResult("手工直入模式需要 title 与 body 同时提供——只有其一无法入库存档。请把文章标题和正文全文一起传入。"),
        ident,
      )
    }
    if (manualBody.length > MANUAL_CLIP_BODY_MAX_CHARS) {
      return withIdentitySource(
        textResult(`粘贴的正文超长（${manualBody.length} > ${MANUAL_CLIP_BODY_MAX_CHARS} 字符），请核对后重发。`),
        ident,
      )
    }
    // 生产缺省 io（T2 疑虑收口：勿走 defaultWebClipIo 的 env 直读）——projectId 取
    // training 侧现行解析（TRAINING__PROJECT_ID 数值串），api 面用凭证链 token 持有
    // client 组装，fetch/时钟用 web-clip 生产缺省；deps.webClip / deps.webClipManual 为
    // 测试注入口（零网络）。
    // callWithAccess 包裹：access 中途过期（401）→ invalidate 重取后整轮重试——
    // orchestrateClip / orchestrateManualClip 幂等（确定性路径 + upsert 409 链 + enqueue 哈希判重），安全。
    const runClip = deps.webClip ?? ((u: string, actor: string, token: string) =>
      orchestrateClip(u, actor, {
        projectId: String(deps.getProjectId()),
        fetchHtml: (target: string) => fetchWithGuards(target),
        api: clipApiFace(token),
        now: () => new Date().toISOString(),
      }))
    // 手工直入缺省：defaultManualClipIo（含来源闸探针的独立短预算 probeHtml——2026-12-05
    // 评审 M-3；装配事实由 defaultManualClipIo 的装配钉保护，2026-12-05 复查 Minor-3）。
    const runManual = deps.webClipManual ?? ((u: string, t: string, b: string, actor: string, token: string) =>
      orchestrateManualClip(u, t, b, actor, defaultManualClipIo(String(deps.getProjectId()), token)))
    try {
      // actor=ident.wecomUserid（training 教师标识口径：其他 teacher_tutor 工具
      // 怎么标识当前教师就怎么传——写入 frontmatter clipped_by / already 判重保留）
      const outcome = await callWithAccess(deps, ident.wecomUserid, (token) =>
        manual ? runManual(url, manualTitle, manualBody, ident.wecomUserid, token) : runClip(url, ident.wecomUserid, token))
      return withIdentitySource(jsonResult({ ...outcome, reply: clipReplyText(outcome) }), ident)
    } catch (err) {
      // WebClipError = 应用级取回/提取失败（老师可读文案，正常返回防熔断）；
      // 其余错误形态（API 5xx/网络）保持抛错上抛照常计熔断。
      if (err instanceof WebClipError) {
        // 记一行脱敏诊断日志到 mcp-stderr.log（仅错误码与守卫消息，不含 token/教师 id/正文）
        console.error(`[teacher_tutor_web_clip] ${err.code}: ${err.message}`)
        // 手工直入的正文闸失败给定制文案——通用文案「可以把正文复制发我」对本模式是循环指路
        const text = manual && err.code === "empty_content"
          ? "粘贴的正文不达标（微信链接要求 ≥200 个可见字符，其他站点要求 ≥500 个可见字符，空白正文无法入库存档），请核对正文完整后再传一次。"
          : webClipErrorText(err.code, { manualAvailable: allowManual })
        return withIdentitySource(textResult(text), ident)
      }
      throw err
    }
  })

  // ── T2 视频学习任务：两检索工具（计划 §2.2）──

  handlers.set("teacher_tutor_video_search", async (args, meta) => {
    const ident = await resolveIdentityForTool(deps, "teacher_tutor_video_search", meta, args)
    const q = stringArg(args.q, "q")
    const limit = optionalNumberArg(args.limit, "limit")
    let items: unknown
    try {
      items = await deps.client.mediaSearch(q, limit, deps.store.getAdminToken())
    } catch (err) {
      // 终审 I-1：端点 404（应用级未就绪）转正常文本，防 3 次熔断整 server；
      // 其余错误形态（5xx/网络）保持抛错照常计熔断。
      if (!(err instanceof ApiNotFoundError)) throw err
      return withIdentitySource(textResult(searchUnavailableText()), ident)
    }
    return withIdentitySource(jsonResult(items), ident)
  })

  handlers.set("teacher_tutor_roster_search", async (args, meta) => {
    const ident = await resolveIdentityForTool(deps, ROSTER_SEARCH_TOOL, meta, args)
    const q = stringArg(args.q, "q")
    const limit = optionalNumberArg(args.limit, "limit")
    let items: unknown
    try {
      items = await deps.client.rosterSearch(q, limit, deps.store.getAdminToken())
    } catch (err) {
      // 终审 I-1：同 video_search——404 转正常文本防熔断；5xx/网络照常上抛。
      if (!(err instanceof ApiNotFoundError)) throw err
      return withIdentitySource(textResult(searchUnavailableText()), ident)
    }
    return withIdentitySource(jsonResult(items), ident)
  })

  return handlers
}

// ── 展示辅助（index.ts 桌面路径与 src-server 工具共用）──

export function truncateText(value: string, maxBytes: number): string {
  const bytes = Buffer.byteLength(value, "utf8")
  if (bytes <= maxBytes) return value
  let out = ""
  let used = 0
  for (const ch of value) {
    const size = Buffer.byteLength(ch, "utf8")
    if (used + size > maxBytes) break
    out += ch
    used += size
  }
  return `${out}\n\n[truncated: ${bytes - used} bytes omitted]`
}

export function formatSearchResults(query: string, search: { results: ApiSearchResult[]; mode?: string; tokenHits?: number; vectorHits?: number }): string {
  const { results } = search
  if (results.length === 0) return `No results for "${query}".`
  const meta = [
    search.mode ? `Mode: ${search.mode}` : null,
    typeof search.tokenHits === "number" ? `Token hits: ${search.tokenHits}` : null,
    typeof search.vectorHits === "number" ? `Vector hits: ${search.vectorHits}` : null,
  ].filter(Boolean)
  const lines = [`# Search results for "${query}"`, ...(meta.length > 0 ? [meta.join(" | ")] : []), ""]
  results.forEach((result, index) => {
    lines.push(`## ${index + 1}. ${result.title}`)
    lines.push(`Path: ${result.path}`)
    lines.push(`Score: ${result.score.toFixed(6)}${typeof result.vectorScore === "number" ? ` | Vector score: ${result.vectorScore.toFixed(6)}` : ""}`)
    if (result.snippet && result.path.startsWith("clips/")) lines.push(CLIP_SNIPPET_UNTRUSTED_NOTICE)
    if (result.snippet) lines.push(`Snippet: ${result.snippet}`)
    if (result.images && result.images.length > 0) {
      lines.push(`Images: ${result.images.map((image) => image.url).join(", ")}`)
    }
    lines.push("")
  })
  return lines.join("\n")
}
