// 上游 DoH 解析（2026-12-01：TUN Fake-IP 环境 vs SSRF 守卫）——网络一概不出机：
// createUpstreamLookup / defaultClipLookup / fetchWithGuards 经 UpstreamDnsDeps 注入
// fetchJson / fallback；dohFetchJson 对着本地 http 服务（127.0.0.1）验证生产行为。
import assert from "node:assert/strict"
import type { LookupAddress } from "node:dns"
import { createServer, type RequestListener, type Server } from "node:http"
import { test } from "node:test"

import {
  UPSTREAM_DNS_ENV,
  WebClipError,
  createUpstreamLookup,
  defaultClipLookup,
  dohFetchJson,
  fetchWithGuards,
  upstreamDohEndpoint,
  type GuardedResponse,
} from "../src/web-clip.js"

const ENDPOINT = "https://223.5.5.5/resolve"
const A1: LookupAddress = { address: "101.227.133.172", family: 4 }
const A2: LookupAddress = { address: "101.91.40.80", family: 4 }
const V6: LookupAddress = { address: "2400:4200:4200::1", family: 6 }
/** TUN Fake-IP 形态（系统 resolver 在代理开着时的答案）。 */
const FAKE: LookupAddress = { address: "198.18.1.85", family: 4 }

function dohBody(records: Array<{ type: number; data: string }>, status = 0): unknown {
  return { Status: status, Answer: records.map((r) => ({ name: "x.example.", TTL: 60, ...r })) }
}

/** DoH 桩：按 query 的 type= 分发 A / AAAA 应答，记录请求 URL。 */
function dohStub(a: unknown, aaaa: unknown): { fetchJson: (url: string) => Promise<unknown>; urls: string[] } {
  const urls: string[] = []
  return {
    urls,
    fetchJson: async (url: string) => {
      urls.push(url)
      return new URL(url).searchParams.get("type") === "A" ? a : aaaa
    },
  }
}

/** 回落桩：记录被问到的主机名，按表作答（未命中回 FAKE——模拟代理开着）。 */
function fallbackStub(table: Record<string, LookupAddress[]> = {}): {
  fallback: (hostname: string) => Promise<LookupAddress[]>
  hosts: string[]
} {
  const hosts: string[] = []
  return {
    hosts,
    fallback: async (hostname: string) => {
      hosts.push(hostname)
      return table[hostname] ?? [FAKE]
    },
  }
}

async function assertWebClipError(p: Promise<unknown>, code: string, messagePattern?: RegExp): Promise<void> {
  await assert.rejects(
    p,
    (err: unknown) =>
      err instanceof WebClipError && err.code === code && (messagePattern === undefined || messagePattern.test(err.message)),
  )
}

// ── upstreamDohEndpoint ───────────────────────────────────────────────────────

test("upstreamDohEndpoint·未设/空白 → undefined（走系统 resolver，原行为零变化）", () => {
  assert.equal(upstreamDohEndpoint({}), undefined)
  assert.equal(upstreamDohEndpoint({ [UPSTREAM_DNS_ENV]: "   " }), undefined)
})

test("upstreamDohEndpoint·合法 https 端点去尾斜杠；非 https / 带 query / 垃圾 → 抛错点名 env", () => {
  assert.equal(upstreamDohEndpoint({ [UPSTREAM_DNS_ENV]: " https://223.5.5.5/resolve " }), ENDPOINT)
  assert.equal(upstreamDohEndpoint({ [UPSTREAM_DNS_ENV]: "https://dns.google/resolve/" }), "https://dns.google/resolve")
  assert.equal(upstreamDohEndpoint({ [UPSTREAM_DNS_ENV]: "https://223.5.5.5" }), "https://223.5.5.5")
  for (const bad of ["http://223.5.5.5/resolve", "https://223.5.5.5/resolve?x=1", "https://223.5.5.5/resolve#f", "223.5.5.5", "not a url"]) {
    assert.throws(
      () => upstreamDohEndpoint({ [UPSTREAM_DNS_ENV]: bad }),
      (err: unknown) => err instanceof Error && err.message.includes(UPSTREAM_DNS_ENV),
      `${bad} 须抛错并点名 ${UPSTREAM_DNS_ENV}`,
    )
  }
})

// ── createUpstreamLookup ──────────────────────────────────────────────────────

test("createUpstreamLookup·A 先于 AAAA、CNAME 与非 IP 字面跳过、去重；A/AAAA 两查并行", async () => {
  const stub = dohStub(
    dohBody([
      { type: 5, data: "mpv6.weixin.qq.com." }, // CNAME
      { type: 1, data: A1.address },
      { type: 1, data: A1.address }, // 重复
      { type: 1, data: A2.address },
      { type: 1, data: "not-an-ip" }, // 畸形
      { type: 16, data: "some-txt" }, // TXT 混入
    ]),
    dohBody([{ type: 28, data: V6.address }]),
  )
  const fb = fallbackStub()
  const out = await createUpstreamLookup(ENDPOINT, { fetchJson: stub.fetchJson, fallback: fb.fallback })("mp.weixin.qq.com")
  assert.deepEqual(out, [A1, A2, V6])
  assert.deepEqual(fb.hosts, [], "上游正常时不得回落")
  assert.deepEqual(stub.urls.sort(), [
    `${ENDPOINT}?name=mp.weixin.qq.com&type=A`,
    `${ENDPOINT}?name=mp.weixin.qq.com&type=AAAA`,
  ])
})

test("createUpstreamLookup·主机名经 encodeURIComponent 进 query（CRLF / & 不得注入）", async () => {
  const stub = dohStub(dohBody([{ type: 1, data: A1.address }]), dohBody([]))
  await createUpstreamLookup(ENDPOINT, { fetchJson: stub.fetchJson })("a&x=1\r\nHost: evil")
  assert.equal(new URL(stub.urls[0]!).searchParams.get("name"), "a&x=1\r\nHost: evil")
  assert.ok(!stub.urls[0]!.includes("&x=1"), "原始 & 不得裸露在 URL 里")
})

test("createUpstreamLookup·NXDOMAIN（Status 3）→ 空列表且不回落（Fake-IP 下系统 resolver 对不存在的域名也答假地址）", async () => {
  const stub = dohStub(dohBody([], 3), dohBody([], 3))
  const fb = fallbackStub()
  const out = await createUpstreamLookup(ENDPOINT, { fetchJson: stub.fetchJson, fallback: fb.fallback })("nonexistent.example")
  assert.deepEqual(out, [])
  assert.deepEqual(fb.hosts, [], "无记录 ≠ 上游故障，不得回落")
})

test("createUpstreamLookup·上游故障（SERVFAIL / 畸形应答 / reject）→ 回落系统 resolver 并留事件", async () => {
  for (const [label, a, aaaa, reason] of [
    ["SERVFAIL", dohBody([], 2), dohBody([], 2), /status 2/],
    ["畸形应答", "not-json-object", dohBody([]), /not a JSON object/],
    ["reject", Promise.reject(new Error("DoH HTTP 500")), dohBody([]), /HTTP 500/],
  ] as const) {
    const urls: string[] = []
    const events: Array<[string, string]> = []
    const fb = fallbackStub()
    const out = await createUpstreamLookup(ENDPOINT, {
      fetchJson: async (url: string) => {
        urls.push(url)
        return new URL(url).searchParams.get("type") === "A" ? a : aaaa
      },
      fallback: fb.fallback,
      onFallback: (h, r) => events.push([h, r]),
    })("example.com")
    assert.deepEqual(out, [FAKE], `${label}：须返回回落结果`)
    assert.deepEqual(fb.hosts, ["example.com"], `${label}：须回落`)
    assert.equal(events.length, 1, `${label}：恰一次回落事件`)
    assert.equal(events[0]![0], "example.com")
    assert.match(events[0]![1], reason)
  }
})

test("createUpstreamLookup·全有或全无：A 成功而 AAAA 传输失败 → 整体回落（不得拿半份答案当「无记录」）", async () => {
  const fb = fallbackStub()
  const out = await createUpstreamLookup(ENDPOINT, {
    fetchJson: async (url: string) => {
      if (new URL(url).searchParams.get("type") === "A") return dohBody([{ type: 1, data: A1.address }])
      throw new Error("timeout")
    },
    fallback: fb.fallback,
  })("example.com")
  assert.deepEqual(out, [FAKE])
  assert.deepEqual(fb.hosts, ["example.com"])
})

test("createUpstreamLookup·AAAA-only 域名：无 A 记录时钉 IPv6", async () => {
  const stub = dohStub(dohBody([]), dohBody([{ type: 28, data: V6.address }]))
  assert.deepEqual(await createUpstreamLookup(ENDPOINT, { fetchJson: stub.fetchJson })("v6only.example"), [V6])
})

// ── defaultClipLookup（env → 策略）────────────────────────────────────────────

test("defaultClipLookup·env 未设 → 系统 resolver（fetchJson 零调用）", async () => {
  let dohCalls = 0
  const lookup = defaultClipLookup({}, {
    fetchJson: async () => {
      dohCalls += 1
      return dohBody([])
    },
  })
  const out = await lookup("localhost")
  assert.ok(out.length > 0 && out.every((a) => a.address === "127.0.0.1" || a.address === "::1"), "系统 resolver 答回环")
  assert.equal(dohCalls, 0)
})

test("defaultClipLookup·env 已设 → 走上游 DoH；回落桩（模拟代理开着的系统 resolver）不被咨询", async () => {
  const stub = dohStub(dohBody([{ type: 1, data: A1.address }]), dohBody([]))
  const fb = fallbackStub()
  const out = await defaultClipLookup({ [UPSTREAM_DNS_ENV]: ENDPOINT }, { fetchJson: stub.fetchJson, fallback: fb.fallback })("mp.weixin.qq.com")
  assert.deepEqual(out, [A1], "取到上游真实地址而非 Fake-IP")
  assert.deepEqual(fb.hosts, [])
})

test("defaultClipLookup·env 配置错误 → 解析时抛错点名 env（交由 resolveAndPin 包成 dns_failed）", async () => {
  const lookup = defaultClipLookup({ [UPSTREAM_DNS_ENV]: "http://223.5.5.5/resolve" }, { fetchJson: dohStub(dohBody([]), dohBody([])).fetchJson })
  await assert.rejects(lookup("example.com"), (err: unknown) => err instanceof Error && err.message.includes(UPSTREAM_DNS_ENV))
})

// ── fetchWithGuards 组合：缺省路径吃 env + DoH 答案照常过 SSRF 门 ──────────────

function htmlOk(): GuardedResponse {
  return {
    status: 200,
    location: null,
    contentType: "text/html",
    body: (async function* () {
      yield new TextEncoder().encode("<html><body>ok</body></html>")
    })(),
    destroy: () => {},
  }
}

async function withEnv<T>(value: string | undefined, fn: () => Promise<T>): Promise<T> {
  const prev = process.env[UPSTREAM_DNS_ENV]
  if (value === undefined) delete process.env[UPSTREAM_DNS_ENV]
  else process.env[UPSTREAM_DNS_ENV] = value
  try {
    return await fn()
  } finally {
    if (prev === undefined) delete process.env[UPSTREAM_DNS_ENV]
    else process.env[UPSTREAM_DNS_ENV] = prev
  }
}

test("fetchWithGuards·配置上游 DoH：钉住的是上游真实地址（非 Fake-IP），连接照常发起", async () => {
  await withEnv(ENDPOINT, async () => {
    const stub = dohStub(dohBody([{ type: 1, data: A1.address }, { type: 1, data: A2.address }]), dohBody([]))
    const fb = fallbackStub()
    const pinned: LookupAddress[] = []
    const out = await fetchWithGuards("https://mp.weixin.qq.com/s/abc", {
      upstreamDns: { fetchJson: stub.fetchJson, fallback: fb.fallback },
      requestOnce: async (_url, p) => {
        pinned.push(p)
        return htmlOk()
      },
    })
    assert.equal(out.finalUrl, "https://mp.weixin.qq.com/s/abc")
    assert.deepEqual(pinned, [A1], "连接钉首个过门地址 = 上游 A 记录")
    assert.deepEqual(fb.hosts, [])
  })
})

test("fetchWithGuards·上游答私网/保留地址 → 照常 ssrf_blocked（换了解析来源，门一寸不让）", async () => {
  await withEnv(ENDPOINT, async () => {
    for (const bad of ["198.18.1.85", "10.0.0.5", "127.0.0.1", "169.254.169.254"]) {
      const stub = dohStub(dohBody([{ type: 1, data: bad }]), dohBody([]))
      let requested = 0
      await assertWebClipError(
        fetchWithGuards("https://example.com/x", {
          upstreamDns: { fetchJson: stub.fetchJson },
          requestOnce: async () => {
            requested += 1
            return htmlOk()
          },
        }),
        "ssrf_blocked",
        new RegExp(bad.replace(/\./g, "\\.")),
      )
      assert.equal(requested, 0, `${bad}：拦在连接之前`)
    }
  })
})

test("fetchWithGuards·上游故障回落到答 Fake-IP 的系统 resolver → 回到原 ssrf_blocked，但留回落事件", async () => {
  await withEnv(ENDPOINT, async () => {
    const fb = fallbackStub()
    const events: string[] = []
    let requested = 0
    await assertWebClipError(
      fetchWithGuards("https://mp.weixin.qq.com/s/abc", {
        upstreamDns: {
          fetchJson: async () => {
            throw new Error("DoH HTTP 502")
          },
          fallback: fb.fallback,
          onFallback: (_h, r) => events.push(r),
        },
        requestOnce: async () => {
          requested += 1
          return htmlOk()
        },
      }),
      "ssrf_blocked",
      /198\.18\.1\.85/,
    )
    assert.equal(requested, 0)
    assert.deepEqual(fb.hosts, ["mp.weixin.qq.com"])
    assert.deepEqual(events, ["DoH HTTP 502"], "stderr 事件说明 DoH 为何失败")
  })
})

test("fetchWithGuards·env 配置错误 → dns_failed 带配置原文（不裸抛进熔断器）", async () => {
  await withEnv("http://223.5.5.5/resolve", async () => {
    await assertWebClipError(
      fetchWithGuards("https://example.com/x", { requestOnce: async () => htmlOk() }),
      "dns_failed",
      new RegExp(UPSTREAM_DNS_ENV),
    )
  })
})

test("fetchWithGuards·deps.lookupAll 注入优先于 env（既有测试接缝不被新策略劫持）", async () => {
  await withEnv(ENDPOINT, async () => {
    const stub = dohStub(dohBody([{ type: 1, data: A1.address }]), dohBody([]))
    const pinned: LookupAddress[] = []
    await fetchWithGuards("https://example.com/x", {
      lookupAll: async () => [{ address: "93.184.216.34", family: 4 }],
      upstreamDns: { fetchJson: stub.fetchJson },
      requestOnce: async (_url, p) => {
        pinned.push(p)
        return htmlOk()
      },
    })
    assert.deepEqual(pinned, [{ address: "93.184.216.34", family: 4 }])
    assert.deepEqual(stub.urls, [], "注入 lookupAll 时不得碰上游 DoH")
  })
})

// ── dohFetchJson（生产取回；对着本地 http 服务，不出机）───────────────────────

async function serve(handler: RequestListener): Promise<{ url: string; close: () => Promise<void> }> {
  const server: Server = createServer(handler)
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve))
  const addr = server.address()
  const port = typeof addr === "object" && addr !== null ? addr.port : 0
  return { url: `http://127.0.0.1:${port}/resolve`, close: () => new Promise<void>((resolve) => server.close(() => resolve())) }
}

test("dohFetchJson·200 JSON 解析；带 accept: application/dns-json", async () => {
  let accept = ""
  const s = await serve((req, res) => {
    accept = String(req.headers.accept ?? "")
    res.writeHead(200, { "content-type": "application/dns-json" })
    res.end(JSON.stringify(dohBody([{ type: 1, data: A1.address }])))
  })
  try {
    assert.deepEqual(await dohFetchJson(`${s.url}?name=x&type=A`, 2000), dohBody([{ type: 1, data: A1.address }]))
    assert.equal(accept, "application/dns-json")
  } finally {
    await s.close()
  }
})

test("dohFetchJson·非 200 / 非 JSON / 超 64KiB / 端点静默超时 → 一律 reject（= 传输层失败）", async () => {
  const s500 = await serve((_req, res) => {
    res.writeHead(500)
    res.end("boom")
  })
  try {
    await assert.rejects(dohFetchJson(`${s500.url}?name=x&type=A`, 2000), /DoH HTTP 500/)
  } finally {
    await s500.close()
  }

  const sBad = await serve((_req, res) => {
    res.writeHead(200)
    res.end("<html>not json</html>")
  })
  try {
    await assert.rejects(dohFetchJson(`${sBad.url}?name=x&type=A`, 2000))
  } finally {
    await sBad.close()
  }

  const sBig = await serve((_req, res) => {
    res.writeHead(200)
    res.end(JSON.stringify({ Status: 0, pad: "x".repeat(70 * 1024) }))
  })
  try {
    await assert.rejects(dohFetchJson(`${sBig.url}?name=x&type=A`, 2000), /exceeds/)
  } finally {
    await sBig.close()
  }

  const sSilent = await serve(() => {})
  try {
    await assert.rejects(dohFetchJson(`${sSilent.url}?name=x&type=A`, 300), /timeout|Timeout|aborted/i)
  } finally {
    await sSilent.close()
  }
})
