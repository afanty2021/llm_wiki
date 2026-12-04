import assert from "node:assert/strict"
import { test } from "node:test"

import {
  WebClipError,
  buildSourceMarkdown,
  normalizeUrl,
  orchestrateClip,
  orchestrateManualClip,
  urlHash8,
  type ClipApiLike,
  type ClipOutcome,
  type FetchGuardResult,
  type WebClipIo,
} from "../src/web-clip.js"

// ── 编排层测试（fake io，零网络）：来源闸（fetch-first）+ hash 判重 ──────────────
// 背景（2026-12-04 企微编造入库事故）：手工直入通道原先①跳过取回（模型可零抓取自撰
// body 直灌库）②判重键 = `clips/<标题slug>-<urlhash8>.md` 全路径（同 URL 换标题即绕过）。
// 修复：①orchestrateManualClip 先探取回——能自动提取就拒收手工正文（fetchable_url）；
// ②commitClip 在路径判重未命中时按 `-<urlhash8>.md` 后缀扫 sources/clips/ 目录，
// 同 URL 异名旧藏 → status "already" 重定向到既有件。

const WX_URL = "https://mp.weixin.qq.com/s/xvQDhNgxPEOPs955b_gAcg"
const WX_NORMALIZED = normalizeUrl(WX_URL)
const WX_HASH = urlHash8(WX_NORMALIZED)

/** 可提取的微信文章夹具：可见字符 ≥200（WEIXIN_MIN_BODY_CHARS）。 */
const LONG_PARA = "课堂结尾的三分钟往往被铃声吞没。".repeat(14)
function articleHtml(title: string, para: string): string {
  return `<html><head><title>${title}</title></head><body><article><h1>${title}</h1><p>${para}</p></article></body></html>`
}
function fetchResult(html: string, finalUrl = WX_NORMALIZED): FetchGuardResult {
  return { bytes: new TextEncoder().encode(html), contentType: "text/html; charset=utf-8", finalUrl }
}

interface FakeApiCalls {
  writeSource: string[]
  upsertPage: string[]
  embed: string[]
  ingest: string[][]
  listCalls: number
}

/** fake ClipApiLike：pages = 页路径→md 内容；clipNames = sources/clips/ 目录列表（Error 注入失败）。 */
function fakeApi(pages: Record<string, string>, clipNames: string[] | Error): { api: ClipApiLike; calls: FakeApiCalls } {
  const calls: FakeApiCalls = { writeSource: [], upsertPage: [], embed: [], ingest: [], listCalls: 0 }
  const api: ClipApiLike = {
    async getPage(path: string) {
      const content = pages[path]
      return content === undefined ? null : { content, updated_at: "2026-11-30T13:49:00Z" }
    },
    async writeSource(path: string) {
      calls.writeSource.push(path)
    },
    async upsertPage(path: string) {
      calls.upsertPage.push(path)
      return "created"
    },
    async embedPage(path: string) {
      calls.embed.push(path)
    },
    async createIngestJob(paths: string[]) {
      calls.ingest.push(paths)
      return { job_id: "job-1" }
    },
    async listClipsDir() {
      calls.listCalls += 1
      if (clipNames instanceof Error) throw clipNames
      return clipNames
    },
  }
  return { api, calls }
}

function fakeIo(api: ClipApiLike, fetchHtml: (url: string) => Promise<FetchGuardResult>, projectId = "916"): WebClipIo {
  return { projectId, fetchHtml, api, now: () => "2026-12-04T15:00:00.000Z" }
}

async function assertWebClipErrorAsync(fn: () => Promise<unknown>, code: string): Promise<void> {
  await assert.rejects(fn, (err: unknown) => err instanceof WebClipError && err.code === code)
}

function assertNoWrites(calls: FakeApiCalls, why: string): void {
  assert.equal(calls.writeSource.length, 0, `${why}: 不得写源文件`)
  assert.equal(calls.upsertPage.length, 0, `${why}: 不得 upsert 页`)
  assert.equal(calls.embed.length, 0, `${why}: 不得嵌向量`)
  assert.equal(calls.ingest.length, 0, `${why}: 不得入队`)
}

/** already 路径（路径/hash 判重共用）：零新写入，但恒入队口径对既有件补一次整理（I6）。 */
function assertAlreadyNoNewWrites(calls: FakeApiCalls, dupName: string, why: string): void {
  assert.equal(calls.writeSource.length, 0, `${why}: 不得写源文件`)
  assert.equal(calls.upsertPage.length, 0, `${why}: 不得 upsert 页`)
  assert.equal(calls.embed.length, 0, `${why}: 不得嵌向量`)
  assert.deepEqual(calls.ingest, [[`sources/clips/${dupName}`]], `${why}: 恒入队口径——对既有件补一次整理（I6）`)
}

// ── 来源闸（2026-12-04 事故根治②）：能自动提取的链接拒收手工正文 ──

test("来源闸·链接可自动提取 → WebClipError('fetchable_url')，零写入（模型自撰 body 被挡在库外）", async () => {
  const { api, calls } = fakeApi({}, [])
  const io = fakeIo(api, async () => fetchResult(articleHtml("先给甜头，再谈坚持", LONG_PARA)))
  await assertWebClipErrorAsync(
    () => orchestrateManualClip(WX_URL, "编造标题", LONG_PARA, "t1", io),
    "fetchable_url",
  )
  assertNoWrites(calls, "可自动抓取的链接拒收手工正文")
})

test("来源闸·取回失败（ssrf_blocked）→ 放行手工正文，正常入库 manual 模式", async () => {
  const { api, calls } = fakeApi({}, [])
  const io = fakeIo(api, async () => {
    throw new WebClipError("ssrf_blocked", "wall")
  })
  const outcome = await orchestrateManualClip(WX_URL, "手工粘贴的文章", LONG_PARA, "t1", io)
  assert.equal(outcome.status, "created")
  assert.equal(outcome.clipMode, "manual")
  assert.ok((outcome.bodyChars ?? 0) >= 200, "正文可见字符数须 ≥ 微信阈值")
  assert.equal(calls.writeSource.length, 1, "放行路径恰好写一次源文件")
})

test("来源闸·取回成功但提取失败（壳页/验证码页 empty_content）→ 放行手工正文", async () => {
  const { api, calls } = fakeApi({}, [])
  const thin = `<html><head><title>验证</title></head><body><p>请拖动滑块完成验证</p></body></html>`
  const io = fakeIo(api, async () => fetchResult(thin))
  const outcome = await orchestrateManualClip(WX_URL, "手工粘贴的文章", LONG_PARA, "t1", io)
  assert.equal(outcome.status, "created", "提取不出正文的链接才是手工通道的用途")
  assert.equal(calls.writeSource.length, 1)
})

test("来源闸·解码失败（undecodable）→ 放行手工正文", async () => {
  const { api, calls } = fakeApi({}, [])
  const io = fakeIo(api, async () => ({
    bytes: new Uint8Array(64).fill(0x80),
    contentType: "text/html; charset=utf-8",
    finalUrl: WX_NORMALIZED,
  }))
  const outcome = await orchestrateManualClip(WX_URL, "手工粘贴的文章", LONG_PARA, "t1", io)
  assert.equal(outcome.status, "created")
  assert.equal(calls.writeSource.length, 1)
})

// ── hash 判重（2026-12-04 事故根治①）：同 URL 异名旧藏 → already 重定向 ──

/** 既有剪藏页（不同标题、同 URL hash）：11-30 真实件的事故复刻形态。 */
function dupFixture() {
  const dupName = `先给甜头-再谈坚持-英语学习的动力从哪里来-${WX_HASH}.md`
  const dupContent = buildSourceMarkdown({
    title: "先给甜头，再谈坚持",
    url: WX_NORMALIZED,
    clippedAt: "2026-11-30T13:49:00.000Z",
    clippedBy: "王老师",
    body: "正文。",
  })
  return { dupName, pages: { [`clips/${dupName}`]: dupContent } }
}

async function assertAlreadyRedirected(outcome: ClipOutcome, calls: FakeApiCalls, dupName: string, why: string): Promise<void> {
  assert.equal(outcome.status, "already", why)
  assert.equal(outcome.pagePath, `clips/${dupName}`, `${why}: 页路径重定向到既有件`)
  assert.equal(outcome.sourcePath, `sources/clips/${dupName}`, `${why}: 源路径重定向到既有件`)
  assert.equal(outcome.title, "先给甜头，再谈坚持", `${why}: 标题取既有件 frontmatter`)
  assert.equal(outcome.prevClippedBy, "王老师", `${why}: 收藏人取既有件`)
  assert.equal(outcome.prevClippedAt, "2026-11-30T13:49:00.000Z", `${why}: 收藏时间取既有件`)
  assertAlreadyNoNewWrites(calls, dupName, why)
}

test("hash 判重·手工直入：同 URL 换标题 → already 重定向既有件，零重复写入", async () => {
  const { dupName, pages } = dupFixture()
  const { api, calls } = fakeApi(pages, [dupName, `另一篇文章-12345678.md`])
  const io = fakeIo(api, async () => {
    throw new WebClipError("ssrf_blocked", "wall")
  })
  const outcome = await orchestrateManualClip(WX_URL, "编造的不同标题", LONG_PARA, "t1", io)
  await assertAlreadyRedirected(outcome, calls, dupName, "手工通道同 URL 异名")
  assert.equal(outcome.clipMode, "manual", "载荷仍标注本次调用的模式（未写库，仅回执语义）")
})

test("hash 判重·自动取回：提取标题与既有件不同 → already 重定向既有件", async () => {
  const { dupName, pages } = dupFixture()
  const { api, calls } = fakeApi(pages, [dupName])
  const io = fakeIo(api, async () => fetchResult(articleHtml("英语课堂的最后三分钟", LONG_PARA)))
  const outcome = await orchestrateClip(WX_URL, "t1", io)
  await assertAlreadyRedirected(outcome, calls, dupName, "自动通道同 URL 异名")
})

test("hash 判重·同名既有件走原路径判重（不重复重定向）", async () => {
  const fileName = `手工粘贴的文章-${WX_HASH}.md`
  // 既有件内容与新组稿逐字节一致（同 body + clip_mode: manual）→ changed=false 才是真「零写入」
  const content = buildSourceMarkdown({
    title: "手工粘贴的文章",
    url: WX_NORMALIZED,
    clippedAt: "2026-11-30T13:49:00.000Z",
    clippedBy: "王老师",
    body: LONG_PARA,
    clipMode: "manual",
  })
  const { api, calls } = fakeApi({ [`clips/${fileName}`]: content }, [fileName])
  const io = fakeIo(api, async () => {
    throw new WebClipError("ssrf_blocked", "wall")
  })
  const outcome = await orchestrateManualClip(WX_URL, "手工粘贴的文章", LONG_PARA, "t1", io)
  assert.equal(outcome.status, "already")
  assert.equal(outcome.pagePath, `clips/${fileName}`)
  assert.equal(outcome.prevClippedBy, "王老师")
  assertAlreadyNoNewWrites(calls, fileName, "路径判重命中")
})

test("hash 判重·列表端点失败 → 降级为无 hash 判重（路径判重仍在），正常入库", async () => {
  const { api, calls } = fakeApi({}, new Error("list endpoint 500"))
  const io = fakeIo(api, async () => {
    throw new WebClipError("ssrf_blocked", "wall")
  })
  const outcome = await orchestrateManualClip(WX_URL, "手工粘贴的文章", LONG_PARA, "t1", io)
  assert.equal(outcome.status, "created", "判重辅助是 best-effort：失败不得打断收藏主链")
  assert.equal(calls.writeSource.length, 1)
})

test("hash 判重·同 hash 但非 .md 后缀的目录项不判重", async () => {
  const { api, calls } = fakeApi({}, [`旧文-${WX_HASH}.html`, `${WX_HASH}.md`])
  const io = fakeIo(api, async () => {
    throw new WebClipError("ssrf_blocked", "wall")
  })
  const outcome = await orchestrateManualClip(WX_URL, "手工粘贴的文章", LONG_PARA, "t1", io)
  assert.equal(outcome.status, "created", "判重后缀必须精确为 -<hash8>.md")
  assert.equal(calls.writeSource.length, 1)
})
