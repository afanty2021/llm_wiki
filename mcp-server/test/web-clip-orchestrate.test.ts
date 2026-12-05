import assert from "node:assert/strict"
import { test } from "node:test"

import { ApiHttpError } from "../src/api-client.js"
import { clipApiFace } from "../src/training.js"
import {
  WebClipError,
  buildSourceMarkdown,
  clipFileName,
  extractArticle,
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
// 2026-12-05 评审收口：来源闸只放行内容级码（MANUAL_PROBE_PASS_CODES）、放行留痕、探针走
// probeHtml；判重辅助失败自动通道降级 / 手工通道 fail-closed、401 直通；手工正文不得覆盖
// 既有抓取页；hash 命中核 source_url、多候选取最早；自动通道正文变了就地更新既有件。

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
/** 真实验证码墙的形态：取回成功但页面提不出正文（web-clip.ts extractArticle 的微信正文阈值）。 */
const WALL = (): WebClipError => new WebClipError("empty_content", "weixin body too short (captcha wall)")

interface FakeApiCalls {
  writeSource: string[]
  /** 与 writeSource 同序：写入的 md 全文（断言「写进去的是谁的正文」用）。 */
  writeBodies: string[]
  upsertPage: string[]
  embed: string[]
  ingest: string[][]
  listCalls: number
}

/** fake ClipApiLike：pages = 页路径→md 内容；clipNames = sources/clips/ 目录列表（Error 注入失败）。 */
function fakeApi(pages: Record<string, string>, clipNames: string[] | Error): { api: ClipApiLike; calls: FakeApiCalls } {
  const calls: FakeApiCalls = { writeSource: [], writeBodies: [], upsertPage: [], embed: [], ingest: [], listCalls: 0 }
  const api: ClipApiLike = {
    async getPage(path: string) {
      const content = pages[path]
      return content === undefined ? null : { content, updated_at: "2026-11-30T13:49:00Z" }
    },
    async writeSource(path: string, contents: string) {
      calls.writeSource.push(path)
      calls.writeBodies.push(contents)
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
  return { projectId, fetchHtml, api, now: () => "2026-12-05T02:00:00.000Z" }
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

/** 捕获编排层打到 stderr 的诊断行（放行留痕 / 降级留痕的断言用）。 */
async function withCapturedStderr(fn: () => Promise<void>): Promise<string[]> {
  const lines: string[] = []
  const original = console.error
  console.error = (...args: unknown[]) => {
    lines.push(args.map(String).join(" "))
  }
  try {
    await fn()
  } finally {
    console.error = original
  }
  return lines
}

// ── 来源闸（2026-12-04 事故根治②；2026-12-05 评审 I-2 收窄放行码）──

test("来源闸·链接可自动提取 → WebClipError('fetchable_url')，零写入（模型自撰 body 被挡在库外）", async () => {
  const { api, calls } = fakeApi({}, [])
  const io = fakeIo(api, async () => fetchResult(articleHtml("先给甜头，再谈坚持", LONG_PARA)))
  await assertWebClipErrorAsync(
    () => orchestrateManualClip(WX_URL, "编造标题", LONG_PARA, "t1", io),
    "fetchable_url",
  )
  assertNoWrites(calls, "可自动抓取的链接拒收手工正文")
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

test("来源闸·内容级码 too_large / bad_content_type → 放行手工正文（取回路径确实存不了）", async () => {
  for (const code of ["too_large", "bad_content_type"]) {
    const { api, calls } = fakeApi({}, [])
    const io = fakeIo(api, async () => {
      throw new WebClipError(code, `${code} (fixture)`)
    })
    const outcome = await orchestrateManualClip(WX_URL, "手工粘贴的文章", LONG_PARA, "t1", io)
    assert.equal(outcome.status, "created", `${code} 属手工通道设计用途`)
    assert.equal(calls.writeSource.length, 1)
  }
})

test("来源闸·基础设施级码 dns_failed / fetch_failed → 原样上抛拒收、零写入（取回层故障时闸门不得全开）", async () => {
  for (const code of ["dns_failed", "fetch_failed"]) {
    const { api, calls } = fakeApi({}, [])
    const io = fakeIo(api, async () => {
      throw new WebClipError(code, `${code} (fixture)`)
    })
    await assertWebClipErrorAsync(() => orchestrateManualClip(WX_URL, "手工粘贴的文章", LONG_PARA, "t1", io), code)
    assertNoWrites(calls, `${code}: 取回层故障不放行手工正文`)
    assert.equal(calls.listCalls, 0, `${code}: 探针拒收后不进写链`)
  }
})

test("来源闸·策略级码 ssrf_blocked / redirect_downgrade / too_many_redirects → 原样上抛拒收（守卫拒绝不得经手工通道绕行）", async () => {
  for (const code of ["ssrf_blocked", "redirect_downgrade", "too_many_redirects"]) {
    const { api, calls } = fakeApi({}, [])
    const io = fakeIo(api, async () => {
      throw new WebClipError(code, `${code} (fixture)`)
    })
    await assertWebClipErrorAsync(() => orchestrateManualClip(WX_URL, "手工粘贴的文章", LONG_PARA, "t1", io), code)
    assertNoWrites(calls, `${code}: 策略拒绝不放行手工正文`)
  }
})

test("来源闸·非 WebClipError 的未预期形态 → 原样上抛、零写入（不静默放行自撰正文）", async () => {
  const { api, calls } = fakeApi({}, [])
  const io = fakeIo(api, async () => {
    throw new TypeError("boom: not a WebClipError")
  })
  await assert.rejects(
    () => orchestrateManualClip(WX_URL, "手工粘贴的文章", LONG_PARA, "t1", io),
    (err: unknown) => err instanceof TypeError && err.message === "boom: not a WebClipError",
  )
  assertNoWrites(calls, "程序错误不放行手工正文")
})

test("来源闸·放行留痕：stderr 记探针码（事后可区分撞墙放行与取回层异常）", async () => {
  const { api } = fakeApi({}, [])
  const io = fakeIo(api, async () => {
    throw WALL()
  })
  const lines = await withCapturedStderr(async () => {
    await orchestrateManualClip(WX_URL, "手工粘贴的文章", LONG_PARA, "t1", io)
  })
  assert.ok(
    lines.some((line) => line.startsWith("[web-clip] manual clip: probe empty_content; manual body accepted")),
    `须记录放行码，实际 stderr：${JSON.stringify(lines)}`,
  )
})

test("来源闸·probeHtml 注入时探针走 probeHtml（独立短预算），fetchHtml 零调用", async () => {
  const { api } = fakeApi({}, [])
  const seen: string[] = []
  const io: WebClipIo = {
    projectId: "916",
    fetchHtml: async (url: string) => {
      seen.push(`fetchHtml ${url}`)
      return fetchResult(articleHtml("不该被用到", LONG_PARA))
    },
    probeHtml: async (url: string) => {
      seen.push(`probeHtml ${url}`)
      throw WALL()
    },
    api,
    now: () => "2026-12-05T02:00:00.000Z",
  }
  const outcome = await orchestrateManualClip(WX_URL, "手工粘贴的文章", LONG_PARA, "t1", io)
  assert.equal(outcome.status, "created")
  assert.deepEqual(seen, [`probeHtml ${WX_NORMALIZED}`], "探针恰好一次且走 probeHtml")
})

// ── hash 判重（2026-12-04 事故根治①）：同 URL 异名旧藏 → already 重定向 ──

/** 既有剪藏页（不同标题、同 URL hash）：11-30 真实件的事故复刻形态。 */
function dupFixture(body = "正文。", clippedAt = "2026-11-30T13:49:00.000Z") {
  const dupName = `先给甜头-再谈坚持-英语学习的动力从哪里来-${WX_HASH}.md`
  const dupContent = buildSourceMarkdown({
    title: "先给甜头，再谈坚持",
    url: WX_NORMALIZED,
    clippedAt,
    clippedBy: "王老师",
    body,
  })
  return { dupName, dupContent, pages: { [`clips/${dupName}`]: dupContent } }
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

test("hash 判重·手工直入：同 URL 换标题 → already 重定向既有件，零重复写入；回执不带手工模式字段", async () => {
  const { dupName, pages } = dupFixture()
  const { api, calls } = fakeApi(pages, [dupName, `另一篇文章-12345678.md`])
  const io = fakeIo(api, async () => {
    throw WALL()
  })
  const outcome = await orchestrateManualClip(WX_URL, "编造的不同标题", LONG_PARA, "t1", io)
  await assertAlreadyRedirected(outcome, calls, dupName, "手工通道同 URL 异名")
  assert.equal(calls.listCalls, 1, "路径判重未命中 → 列目录恰好一次")
  assert.equal(outcome.clipMode, undefined, "重定向回执不带 clipMode（落库的既有件不是本次手工正文）")
  assert.equal(outcome.bodyChars, undefined, "重定向回执不带 bodyChars")
})

test("hash 判重·自动取回：提取标题与既有件不同、正文相同 → already 重定向、零写入", async () => {
  const { markdown } = await extractArticle(articleHtml("英语课堂的最后三分钟", LONG_PARA), WX_NORMALIZED)
  const { dupName, pages } = dupFixture(markdown)
  const { api, calls } = fakeApi(pages, [dupName])
  const io = fakeIo(api, async () => fetchResult(articleHtml("英语课堂的最后三分钟", LONG_PARA)))
  const outcome = await orchestrateClip(WX_URL, "t1", io)
  await assertAlreadyRedirected(outcome, calls, dupName, "自动通道同 URL 异名、正文未变")
})

test("hash 判重·自动取回：正文变了 → 就地更新既有件（标题/收藏人/时刻沿用既有页，不另起新文件）", async () => {
  const { dupName, pages } = dupFixture("旧版正文。")
  const { api, calls } = fakeApi(pages, [dupName])
  const io = fakeIo(api, async () => fetchResult(articleHtml("英语课堂的最后三分钟", LONG_PARA)))
  const outcome = await orchestrateClip(WX_URL, "李老师", io)
  assert.equal(outcome.status, "already")
  assert.equal(outcome.pagePath, `clips/${dupName}`, "仍指向既有件路径")
  assert.equal(outcome.title, "先给甜头，再谈坚持", "标题沿用既有件（文件名与标题绑定）")
  assert.deepEqual(calls.writeSource, [`sources/clips/${dupName}`], "只写既有件，不写新标题路径")
  assert.deepEqual(calls.upsertPage, [`clips/${dupName}`])
  assert.deepEqual(calls.embed, [`clips/${dupName}`], "既有页内容变了须重嵌")
  assert.deepEqual(calls.ingest, [[`sources/clips/${dupName}`]])
  const written = calls.writeBodies[0]!
  assert.match(written, /clipped_by: "王老师"/, "收藏人沿用既有件")
  assert.match(written, /clipped_at: "2026-11-30T13:49:00\.000Z"/, "收藏时刻沿用既有件")
  assert.ok(!written.includes("旧版正文"), "旧正文被新抓取正文替换")
  assert.doesNotMatch(written, /clip_mode/, "抓取正文不带手工标记")
})

test("hash 判重·自动取回：既有件是 manual 页且正文变了 → 就地更新（真实抓取为准），重写后的 md 不带 clip_mode（2026-12-05 复查 Minor-2：declare 该非对称语义并钉）", async () => {
  const title = "手工粘贴的文章"
  const manualDup = `手工粘贴的文章-${WX_HASH}.md`
  const oldManual = buildSourceMarkdown({
    title,
    url: WX_NORMALIZED,
    clippedAt: "2026-11-30T13:49:00.000Z",
    clippedBy: "王老师",
    body: LONG_PARA,
    clipMode: "manual",
  })
  const { api, calls } = fakeApi({ [`clips/${manualDup}`]: oldManual }, [manualDup])
  const io = fakeIo(api, async () => fetchResult(articleHtml(title, LONG_PARA)))
  const outcome = await orchestrateClip(WX_URL, "李老师", io)
  assert.equal(outcome.status, "already")
  assert.equal(outcome.pagePath, `clips/${manualDup}`)
  assert.deepEqual(calls.writeSource, [`sources/clips/${manualDup}`], "自动通道可就地更新既有 manual 页（真实抓取为准——与「手工不覆盖抓取页」非对称，有意为之）")
  assert.doesNotMatch(calls.writeBodies[0]!, /clip_mode/, "重写后的内容已是自动抓取正文，手工标记随之移除")
  assert.match(calls.writeBodies[0]!, /clipped_by: "王老师"/, "收藏人/时刻仍沿用既有页")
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
    throw WALL()
  })
  const outcome = await orchestrateManualClip(WX_URL, "手工粘贴的文章", LONG_PARA, "t1", io)
  assert.equal(outcome.status, "already")
  assert.equal(outcome.pagePath, `clips/${fileName}`)
  assert.equal(outcome.prevClippedBy, "王老师")
  assertAlreadyNoNewWrites(calls, fileName, "路径判重命中")
  assert.equal(calls.listCalls, 0, "路径判重已命中，不列目录")
})

test("hash 判重·手工通道：列表端点失败 → fail-closed（dedupe_unavailable）、零写入、留痕", async () => {
  const { api, calls } = fakeApi({}, new Error("list endpoint 500"))
  const io = fakeIo(api, async () => {
    throw WALL()
  })
  const lines = await withCapturedStderr(async () => {
    await assertWebClipErrorAsync(
      () => orchestrateManualClip(WX_URL, "手工粘贴的文章", LONG_PARA, "t1", io),
      "dedupe_unavailable",
    )
  })
  assertNoWrites(calls, "手工通道判重辅助失败不得继续写")
  assert.ok(lines.some((line) => line.includes("hash dedupe unavailable")), `降级须留痕，实际：${JSON.stringify(lines)}`)
})

test("hash 判重·自动通道：列表端点失败 → 降级纯路径判重正常入库，并留痕", async () => {
  const { api, calls } = fakeApi({}, new Error("list endpoint 500"))
  const io = fakeIo(api, async () => fetchResult(articleHtml("英语课堂的最后三分钟", LONG_PARA)))
  const lines = await withCapturedStderr(async () => {
    const outcome = await orchestrateClip(WX_URL, "t1", io)
    assert.equal(outcome.status, "created", "判重辅助是 best-effort：失败不得打断自动收藏主链")
  })
  assert.equal(calls.writeSource.length, 1)
  assert.ok(lines.some((line) => line.includes("hash dedupe unavailable")), `降级须留痕，实际：${JSON.stringify(lines)}`)
})

test("hash 判重·列表 401 → 原样上抛 ApiHttpError（交给 callWithAccess 整轮重试，不包装成业务拒收）", async () => {
  for (const manual of [true, false]) {
    const { api, calls } = fakeApi({}, new ApiHttpError(401, "LLM Wiki API 401: Unauthorized"))
    const io = fakeIo(api, async () => {
      if (manual) throw WALL()
      return fetchResult(articleHtml("英语课堂的最后三分钟", LONG_PARA))
    })
    await assert.rejects(
      () =>
        manual
          ? orchestrateManualClip(WX_URL, "手工粘贴的文章", LONG_PARA, "t1", io)
          : orchestrateClip(WX_URL, "t1", io),
      (err: unknown) => err instanceof ApiHttpError && err.status === 401,
    )
    assertNoWrites(calls, `${manual ? "手工" : "自动"}通道 401：重试前零写入`)
  }
})

test("hash 判重·自名排除：页缺失 + 目录里只有本次同名源文件（401 整轮重试形态）→ 不当旧藏，照常创建", async () => {
  const fileName = `手工粘贴的文章-${WX_HASH}.md`
  const { api, calls } = fakeApi({}, [fileName])
  const io = fakeIo(api, async () => {
    throw WALL()
  })
  const outcome = await orchestrateManualClip(WX_URL, "手工粘贴的文章", LONG_PARA, "t1", io)
  assert.equal(outcome.status, "created", "自写源文件不是旧藏")
  assert.equal(outcome.pagePath, `clips/${fileName}`)
  assert.deepEqual(calls.writeSource, [`sources/clips/${fileName}`])
  assert.equal(calls.listCalls, 1)
})

test("hash 判重·同 hash 但 source_url 不符（hash8 碰撞 / 历史件）→ 不重定向，走正常创建", async () => {
  const stranger = `另一篇-同hash-${WX_HASH}.md`
  const strangerPage = buildSourceMarkdown({
    title: "另一篇",
    url: "https://example.com/other",
    clippedAt: "2026-11-01T00:00:00.000Z",
    clippedBy: "李老师",
    body: "别的文章。",
  })
  const { api, calls } = fakeApi({ [`clips/${stranger}`]: strangerPage }, [stranger])
  const io = fakeIo(api, async () => {
    throw WALL()
  })
  const outcome = await orchestrateManualClip(WX_URL, "手工粘贴的文章", LONG_PARA, "t1", io)
  assert.equal(outcome.status, "created")
  assert.equal(outcome.pagePath, `clips/手工粘贴的文章-${WX_HASH}.md`, "不得被重定向到出处不符的件")
  assert.equal(calls.writeSource.length, 1)
  assert.deepEqual(calls.ingest, [[`sources/clips/手工粘贴的文章-${WX_HASH}.md`]])
})

test("hash 判重·候选页缺失 → 不算旧藏（出处无法核实，可能是清理残根）", async () => {
  const { dupName } = dupFixture()
  const { api, calls } = fakeApi({}, [dupName])
  const io = fakeIo(api, async () => {
    throw WALL()
  })
  const outcome = await orchestrateManualClip(WX_URL, "手工粘贴的文章", LONG_PARA, "t1", io)
  assert.equal(outcome.status, "created")
  assert.equal(calls.writeSource.length, 1)
})

test("hash 判重·多候选 → 取 clipped_at 最早的一件", async () => {
  const later = `后来重收-同url-${WX_HASH}.md`
  const earlier = `最早收藏-同url-${WX_HASH}.md`
  const mk = (title: string, at: string, by: string) =>
    buildSourceMarkdown({ title, url: WX_NORMALIZED, clippedAt: at, clippedBy: by, body: "正文。" })
  const { api, calls } = fakeApi(
    {
      [`clips/${later}`]: mk("后来重收", "2026-11-20T00:00:00.000Z", "李老师"),
      [`clips/${earlier}`]: mk("最早收藏", "2026-11-02T00:00:00.000Z", "王老师"),
    },
    [later, earlier],
  )
  const io = fakeIo(api, async () => {
    throw WALL()
  })
  const outcome = await orchestrateManualClip(WX_URL, "手工粘贴的文章", LONG_PARA, "t1", io)
  assert.equal(outcome.status, "already")
  assert.equal(outcome.pagePath, `clips/${earlier}`)
  assert.equal(outcome.title, "最早收藏")
  assert.equal(outcome.prevClippedBy, "王老师")
  assertAlreadyNoNewWrites(calls, earlier, "多候选取最早")
})

test("hash 判重·同 hash 但非 .md 后缀的目录项不判重", async () => {
  const { api, calls } = fakeApi({}, [`旧文-${WX_HASH}.html`, `${WX_HASH}.md`])
  const io = fakeIo(api, async () => {
    throw WALL()
  })
  const outcome = await orchestrateManualClip(WX_URL, "手工粘贴的文章", LONG_PARA, "t1", io)
  assert.equal(outcome.status, "created", "判重后缀必须精确为 -<hash8>.md")
  assert.equal(calls.writeSource.length, 1)
})

// ── 手工正文的写面（2026-12-05 评审 I-1）：不得覆盖既有抓取页 ──

test("I-1·手工 body + 同标题既有抓取页（无 clip_mode）→ already、零写入、不替换真实抓取件", async () => {
  const title = "先给甜头，再谈坚持"
  const fileName = clipFileName(title, WX_NORMALIZED)
  const realBody = "## 真实抓取正文\n\n这是自动通道抓到的原文。" + "原文后续段落。".repeat(20)
  const fetchedPage = buildSourceMarkdown({
    title,
    url: WX_NORMALIZED,
    clippedAt: "2026-11-30T13:49:00.000Z",
    clippedBy: "王老师",
    body: realBody,
  })
  const { api, calls } = fakeApi({ [`clips/${fileName}`]: fetchedPage }, [])
  const io = fakeIo(api, async () => {
    throw WALL()
  })
  const fabricated = "这是我第一人称编造出来的完全不同的正文。" + "编造段落继续铺满。".repeat(12) + LONG_PARA
  const lines = await withCapturedStderr(async () => {
    const outcome = await orchestrateManualClip(WX_URL, title, fabricated, "t1", io)
    assert.equal(outcome.status, "already")
    assert.equal(outcome.prevClippedBy, "王老师")
    assert.equal(outcome.prevClippedAt, "2026-11-30T13:49:00.000Z")
    assert.equal(outcome.clipMode, undefined, "覆盖阻断路径不落本次手工正文，回执不带 clipMode（复查 Minor-1：与落库 frontmatter 同源）")
    assert.equal(outcome.bodyChars, undefined, "同上：bodyChars 亦不带")
  })
  assert.equal(calls.writeSource.length, 0, "手工正文不得覆盖既有抓取件")
  assert.equal(calls.upsertPage.length, 0)
  assert.equal(calls.embed.length, 0)
  assert.deepEqual(calls.ingest, [[`sources/clips/${fileName}`]], "恒入队口径保留（对既有件补整理 = no-op）")
  assert.ok(
    lines.some((line) => line.includes("body not applied, existing fetched page kept")),
    `须留痕，实际：${JSON.stringify(lines)}`,
  )
})

test("I-1 对照·既有页本身是 manual → 允许手工覆盖（老师补全/更正自己粘贴的正文）", async () => {
  const title = "手工粘贴的文章"
  const fileName = clipFileName(title, WX_NORMALIZED)
  const oldManual = buildSourceMarkdown({
    title,
    url: WX_NORMALIZED,
    clippedAt: "2026-11-30T13:49:00.000Z",
    clippedBy: "王老师",
    body: LONG_PARA,
    clipMode: "manual",
  })
  const { api, calls } = fakeApi({ [`clips/${fileName}`]: oldManual }, [])
  const io = fakeIo(api, async () => {
    throw WALL()
  })
  const outcome = await orchestrateManualClip(WX_URL, title, `${LONG_PARA}补充的最后一段。`, "李老师", io)
  assert.equal(outcome.status, "already")
  assert.deepEqual(calls.writeSource, [`sources/clips/${fileName}`], "既有 manual 页可被手工正文更新")
  assert.equal(calls.listCalls, 0)
})

// ── 生产装配冒烟（2026-12-05 评审 C-1 / I-4）：真实 clipApiFace + 真实 client + 假传输层 ──

test("生产装配冒烟：clipApiFace(真实 LlmWikiApiClient) 吃到顶层数组列表 → hash 判重生效（12-04 事故场景端到端）", async () => {
  const { dupName, dupContent } = dupFixture()
  const seen: string[] = []
  const transport = (async (input: string | URL | Request, init?: RequestInit): Promise<Response> => {
    const url = new URL(String(input))
    const method = String(init?.method ?? "GET")
    const json = (status: number, value: unknown) =>
      new Response(JSON.stringify(value), { status, headers: { "content-type": "application/json" } })
    if (url.pathname.endsWith("/files/916/list")) {
      // src-server routes/files.rs list_files 的线上形状：Json(Vec<FileEntry>) = 顶层 JSON 数组
      seen.push(
        `${method} ${url.pathname}${url.search} auth=${String((init?.headers as Record<string, string> | undefined)?.Authorization)}`,
      )
      return json(200, [
        { name: "sources", path: "sources", is_dir: true, size: 0, modified: 0 },
        { name: dupName, path: `sources/clips/${dupName}`, is_dir: false, size: 10, modified: 1701336540 },
      ])
    }
    if (url.pathname.endsWith("/projects/916/page")) {
      const path = url.searchParams.get("path") ?? ""
      return path === `clips/${dupName}`
        ? json(200, { content: dupContent, updated_at: "2026-11-30T13:49:05Z" })
        : json(404, { error: "page not found" })
    }
    if (url.pathname.endsWith("/projects/916/ingest")) return json(200, { job_id: "job-1" })
    seen.push(`UNEXPECTED ${method} ${url.pathname}`)
    return json(404, { error: "unrouted" })
  }) as typeof fetch

  // clipApiFace 在构造期捕获全局 fetch——装配那一下用假传输层顶上，装配完立刻还原
  const realFetch = globalThis.fetch
  globalThis.fetch = transport
  let api: ClipApiLike
  try {
    api = clipApiFace("token-under-test")
  } finally {
    globalThis.fetch = realFetch
  }

  const io: WebClipIo = {
    projectId: "916",
    fetchHtml: async () => {
      throw WALL()
    },
    api,
    now: () => "2026-12-05T02:00:00.000Z",
  }
  const outcome = await orchestrateManualClip(WX_URL, "编造的不同标题", LONG_PARA, "t1", io)
  assert.equal(outcome.status, "already", "列表端点的数组响应必须被真实 client 正确解析（C-1 回归钉）")
  assert.equal(outcome.pagePath, `clips/${dupName}`)
  assert.equal(outcome.title, "先给甜头，再谈坚持")
  assert.deepEqual(
    seen,
    [`GET /api/v1/files/916/list?dir=sources%2Fclips auth=Bearer token-under-test`],
    "恰好一次目录列表且带凭证链 token；零写入调用",
  )
})
