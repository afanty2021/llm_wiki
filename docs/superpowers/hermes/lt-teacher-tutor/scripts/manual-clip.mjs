#!/usr/bin/env node
// 手工入库：正文由用户粘贴提供（微信验证墙挡住 teacher_tutor_web_clip 抓取时）。
//
// 写链是 mcp-server/src/web-clip.ts 里 orchestrateClip 第 2–6 步（判重→组稿→写→入队）的
// 手工镜像，不是复用：orchestrateClip 的取回与 extractArticle 在函数内部直接调用、不可注入，
// 粘贴正文进不去。工具写链若改，这里必须同步。镜像的三条契约：
//   1. 判重保留原收藏人与时刻（clipped_at / clipped_by 取既有页 frontmatter，缺落才补当前值）
//   2. 内容有变才 writeSource + upsertPage（先写源文件再 upsert，与工具同序）
//   3. 恒 createIngestJob（ingested_files 按路径 + 内容哈希短路，重复入队近零成本）
// 不调 embedPage：src-server 没有 pages/embed 路由，工具面的 io.api 同样把它桩成 no-op
// （training.ts clipApiFace）——页写入时服务端已顺带维护向量。
//
// 用法：node manual-clip.mjs '<标题>' '<原文URL>' <正文文件.md> [projectId]
// 环境变量：
//   TRAINING__ADMIN_TOKEN   必填（只走环境变量，不落盘不回显）
//   LLM_WIKI_API_BASE_URL   缺省 http://127.0.0.1:8080
//   LLM_WIKI_MCP_DIST       mcp-server/dist/src 目录，缺省 <HOME>/Github/kb-obsidian/llm_wiki/mcp-server/dist/src
// 已知代价：每次运行都要 bind 管理员账号，服务端会轮换其全部活跃 refresh token
// （该账号的其他登录会被登出）——一次性脚本复用不了 MCP 凭证链已取到的 token。
import { readFileSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

const DIST_SRC = (process.env.LLM_WIKI_MCP_DIST ?? "").trim()
  || join(homedir(), "Github/kb-obsidian/llm_wiki/mcp-server/dist/src");
const { normalizeUrl, clipFileName, sanitizeClipTitle, buildSourceMarkdown, clipFrontmatter, WEIXIN_MIN_BODY_CHARS } =
  await import(pathToFileURL(join(DIST_SRC, "web-clip.js")).href);

/** 与 web-clip.ts extractArticle 同口径的可见字符数（先剥不可见字符再去空白）。 */
const INVISIBLE_CHARS = /[\p{C}\u115F\u1160\u3164\uFFA0\u2800]|[\u034F\uFE00-\uFE0F\u{E0100}-\u{E01EF}]/gu;
export function visibleChars(text) {
  return text.replace(INVISIBLE_CHARS, "").replace(/\s+/g, "").length;
}

export function isWeixinArticle(url) {
  try {
    return new URL(url).hostname === "mp.weixin.qq.com";
  } catch {
    return false;
  }
}

/** 正文闸（镜像 extractArticle 的微信阈值；非微信页不设阈值）。不达标即抛错，调用方须保证零写入。 */
export function checkBody(url, body) {
  if (isWeixinArticle(url) && visibleChars(body) < WEIXIN_MIN_BODY_CHARS) {
    throw new Error(
      `正文太短：微信链接要求 ≥${WEIXIN_MIN_BODY_CHARS} 个可见字符（疑似只粘到标题或片段）。未写入任何内容。`,
    );
  }
}

/** 既有页 frontmatter 字符串值（镜像 web-clip.ts frontmatterValue：本工具自产的 JSON 双引号标量走 JSON.parse）。 */
export function frontmatterValue(md, key) {
  const block = /^---\r?\n([\s\S]*?)\r?\n---/.exec(md);
  if (block === null) return undefined;
  const m = new RegExp(`^${key}:\\s*(.*)$`, "m").exec(block[1]);
  if (m === null) return undefined;
  const raw = m[1].trim();
  if (raw === "") return undefined;
  if (raw.startsWith('"')) {
    try {
      const parsed = JSON.parse(raw);
      return typeof parsed === "string" ? parsed : raw;
    } catch {
      return raw;
    }
  }
  return raw;
}

/**
 * 写链（镜像 orchestrateClip）。api 形状 = web-clip.ts 的 ClipApiLike；embedPage 不会被调用。
 * 返回 { status, title, sourcePath, pagePath, upsert, jobId, bodyChars, prevClippedAt?, prevClippedBy? }。
 */
export async function storeClipBody({ title, url, body, actor, api, projectId, now = () => new Date().toISOString() }) {
  const normalized = normalizeUrl(url);
  checkBody(normalized, body);
  const fileName = clipFileName(title, normalized);
  const sourcePath = `sources/clips/${fileName}`;
  const pagePath = `clips/${fileName}`;

  const existing = await api.getPage(pagePath, projectId);
  let clippedAt;
  let clippedBy;
  let prevClippedAt;
  let prevClippedBy;
  if (existing !== null) {
    prevClippedAt = frontmatterValue(existing.content, "clipped_at");
    prevClippedBy = frontmatterValue(existing.content, "clipped_by");
    clippedAt = prevClippedAt ?? now(); // 原样保留；缺落（异常页）补当前值
    clippedBy = prevClippedBy ?? actor;
  } else {
    clippedAt = now();
    clippedBy = actor;
  }
  const input = { title, url: normalized, clippedAt, clippedBy, body };
  const sourceMd = buildSourceMarkdown(input);

  const changed = existing === null || existing.content !== sourceMd;
  let upsert = "skipped";
  if (changed) {
    await api.writeSource(sourcePath, sourceMd, projectId);
    upsert = await api.upsertPage(pagePath, sourceMd, clipFrontmatter(input), projectId);
  }
  const { job_id } = await api.createIngestJob([sourcePath], projectId);

  return {
    status: existing !== null ? "already" : "created",
    title,
    sourcePath,
    pagePath,
    upsert,
    jobId: job_id,
    bodyChars: body.length,
    ...(prevClippedAt === undefined ? {} : { prevClippedAt }),
    ...(prevClippedBy === undefined ? {} : { prevClippedBy }),
  };
}

async function main() {
  const [TITLE, URL, BODY_FILE, projectIdArg] = process.argv.slice(2);
  const PROJECT_ID = projectIdArg ?? ((process.env.TRAINING__PROJECT_ID ?? "").trim() || "614");
  const ACTOR = "HuangZhengBo"; // 管理员本人收藏口径（与 clip 工具 actor=会话身份对齐：管理员会话即本人）
  const BASE = process.env.LLM_WIKI_API_BASE_URL ?? "http://127.0.0.1:8080";
  const TOKEN = (process.env.TRAINING__ADMIN_TOKEN ?? "").trim();
  if (!TITLE || !URL || !BODY_FILE) {
    console.error("usage: node manual-clip.mjs '<title>' '<url>' <body.md> [projectId]");
    process.exit(2);
  }
  if (!TOKEN) {
    console.error("TRAINING__ADMIN_TOKEN not set");
    process.exit(2);
  }
  const title = sanitizeClipTitle(TITLE);
  if (!title) {
    console.error("title sanitized to empty");
    process.exit(2);
  }
  let body;
  try {
    body = new TextDecoder("utf-8", { fatal: true })
      .decode(readFileSync(BODY_FILE))
      .replace(/^\uFEFF/, "")
      .replace(/\n+$/, "\n");
  } catch (err) {
    // 企微导出的 txt 常是 GB18030/GBK：先 iconv -f GB18030 -t UTF-8 再入库
    console.error(`正文文件读不了或不是 UTF-8（企微导出常见 GB18030：先 iconv -f GB18030 -t UTF-8）：${err?.message ?? err}`);
    process.exit(2);
  }
  // 正文闸放在 bind 之前：不达标就不去轮换管理员的 refresh token
  try {
    checkBody(normalizeUrl(URL), body);
  } catch (err) {
    console.error(err?.message ?? err);
    process.exit(2);
  }

  const { LlmWikiApiClient } = await import(pathToFileURL(join(DIST_SRC, "api-client.js")).href);
  const auth = await new LlmWikiApiClient({ baseUrl: BASE, token: TOKEN }).trainingBind(ACTOR, TOKEN);
  const client = new LlmWikiApiClient({ baseUrl: BASE, token: auth.access_token });
  const api = {
    getPage: (path, id) => client.getPage(path, id),
    writeSource: (path, contents, id) => client.writeSource(path, contents, id),
    upsertPage: (path, md, frontmatter, id) => client.upsertPage(path, md, frontmatter, id),
    embedPage: async () => null, // src-server 无 pages/embed 路由（同工具面 clipApiFace）
    createIngestJob: (paths, id) => client.createIngestJob(paths, id),
  };
  const outcome = await storeClipBody({ title, url: URL, body, actor: ACTOR, api, projectId: PROJECT_ID });
  console.log(JSON.stringify(outcome, null, 2));
}

if (process.argv[1] !== undefined && import.meta.url === pathToFileURL(process.argv[1]).href) {
  main().catch((err) => {
    console.error(err?.message ?? err);
    process.exit(1);
  });
}
