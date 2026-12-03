import { useState, useRef, useEffect } from "react"
import { apiClient } from "@/lib/api-client"
import type { IngestJob } from "@/lib/api-types"

interface Props {
  projectId: number
  onDone?: (job: IngestJob) => void
}

// 轮询间隔(ms)。后端 ingest worker 异步执行,前端轮询 getIngestJob 直到终态。
const POLL_INTERVAL_MS = 2000
// 轮询上限,防 worker 卡死导致前端死循环(150 次 × 2s = 5min)。
const POLL_MAX = 150
// delayed（1308 用量上限延迟重投）专用轮询：30s 一跳、12h 兜底上限，**不计入**
// 5min 处理超时——延迟窗最长 5h+，按 2s×150 计会必然误报「摄取超时」。
const DELAYED_POLL_INTERVAL_MS = 30_000
const DELAYED_POLL_MAX = 1440 // 30s × 1440 = 12h
// server ingest stage → 中文标签（spec 2026-08-29 §2 表示法变更）。旧枚举
// parsing/generating 保留映射（部署切换期在飞旧 job 兼容）；未知值裸透传。
const STAGE_LABELS: Record<string, string> = {
  processing: "处理中",
  building_index: "构建索引",
  parsing: "解析中",
  generating: "生成中",
}
const stageLabel = (stage?: string | null) =>
  (stage && STAGE_LABELS[stage]) || stage

// 终态判定:一处定义三处引用(轮询 break / 超时守卫 / 成功分支)。
// succeeded_with_warnings 也是终态(ingest worker mark_job_succeeded_with_warnings),
// 若只补轮询 break 而漏超时守卫,会在第一跳 break 后立刻误报「摄取超时」。
const isTerminalStatus = (status?: string | null) =>
  status === "succeeded" ||
  status === "succeeded_with_warnings" ||
  status === "failed"

/**
 * web 摄取面板:upload → triggerIngest → 轮询 getIngestJob。
 * 不复用桌面 ingest.ts(依赖本地绝对路径 + copy/preprocess),web 走上传→触发→轮询,
 * 服务器零改动。
 *
 * 卸载安全:轮询可能长达 5min(delayed 限流等待最长 12h),组件卸载(切换视图)时用
 * mountedRef 中断 run(),停止后续 fetch 并跳过 setState(防卸载后 setState 警告 + 无谓网络请求)。
 */
export function WebIngestPanel({ projectId, onDone }: Props) {
  const [files, setFiles] = useState<File[]>([])
  const [busy, setBusy] = useState(false)
  const [status, setStatus] = useState("")
  const [error, setError] = useState<string | null>(null)
  const inputRef = useRef<HTMLInputElement>(null)
  const mountedRef = useRef(true)
  useEffect(() => () => { mountedRef.current = false }, [])

  const onSelect = (e: React.ChangeEvent<HTMLInputElement>) => {
    setFiles(Array.from(e.target.files ?? []))
    setError(null)
  }

  const run = async () => {
    if (files.length === 0) return
    setBusy(true)
    setError(null)
    setStatus("上传中…")
    // 卸载守卫:每次 await 后检查,卸载则中断(停止后续 fetch + 跳过 setState)。
    const alive = () => mountedRef.current
    try {
      const paths: string[] = []
      for (let i = 0; i < files.length; i++) {
        const f = files[i]
        try {
          const r = await apiClient.uploadFile(projectId, f, "raw/sources")
          if (!alive()) return
          paths.push(r.path)
        } catch (e) {
          // fail-fast:一文件失败中断整批(部分文件可能已上传到服务器,重试会覆盖)。
          // 错误信息体现文件序号/名,便于定位(非裸抛 HTTP 错误)。
          throw new Error(`文件 ${i + 1}/${files.length}(${f.name})上传失败: ${e instanceof Error ? e.message : e}`)
        }
      }
      setStatus("触发摄取…")
      // triggerIngest 返回 { job_id }(snake_case),非 IngestJob。
      const { job_id } = await apiClient.triggerIngest(projectId, paths)
      if (!alive()) return
      setStatus("处理中…")
      let job: IngestJob | undefined
      // 双计数轮询：处理态沿用 2s×150（worker 卡死守卫）；delayed 30s×1440（12h 兜底）。
      // delayed→恢复处理时处理计数清零重算——重投 job 从头跑，旧计数不该背到新 run 上。
      let processPolls = 0
      let delayedPolls = 0
      let wasDelayed = false
      let timedOut: string | null = null
      for (;;) {
        await new Promise((r) => setTimeout(r, wasDelayed ? DELAYED_POLL_INTERVAL_MS : POLL_INTERVAL_MS))
        if (!alive()) return
        // getIngestJob 返回 IngestJob,id 字段为 .id(非 job_id)。
        job = await apiClient.getIngestJob(job_id)
        if (!alive()) return
        // 终态判定统一走 isTerminalStatus(succeeded/succeeded_with_warnings/failed)。
        if (isTerminalStatus(job.status)) break
        if (job.status === "delayed") {
          delayedPolls++
          if (delayedPolls > DELAYED_POLL_MAX) {
            timedOut = "限流等待超时(12h 未恢复)"
            break
          }
          const resetTime = job.run_at ? new Date(job.run_at).toLocaleTimeString() : null
          setStatus(`限流等待中${resetTime ? `，约 ${resetTime} 重置后自动重试` : "，将自动重试"}…`)
        } else {
          if (wasDelayed) processPolls = 0
          processPolls++
          if (processPolls > POLL_MAX) {
            timedOut = "摄取超时(5min 无终态)"
            break
          }
          setStatus(`处理中… ${stageLabel(job.stage) ?? job.status}`)
        }
        wasDelayed = job.status === "delayed"
      }
      if (timedOut || !job) {
        setError(timedOut ?? "摄取超时(5min 无终态)")
      } else if (job.status === "succeeded") {
        setStatus("完成")
        onDone?.(job)
      } else if (job.status === "succeeded_with_warnings") {
        setStatus("完成（有告警）")
        onDone?.(job)
      } else {
        setError(`摄取失败: ${job.error ?? job.status}`)
      }
    } catch (e) {
      if (alive()) setError(String(e instanceof Error ? e.message : e))
    } finally {
      if (alive()) setBusy(false)
    }
  }

  return (
    <div className="flex flex-col gap-2 p-3 border rounded">
      <input
        ref={inputRef}
        type="file"
        multiple
        aria-label="upload"
        className="hidden"
        onChange={onSelect}
      />
      <button
        onClick={() => inputRef.current?.click()}
        type="button"
        className="px-3 py-1 border rounded"
      >
        选择文件{files.length > 0 ? ` (${files.length})` : ""}
      </button>
      <button
        onClick={run}
        disabled={busy || files.length === 0}
        type="button"
        className="px-3 py-1 bg-blue-600 text-white rounded disabled:opacity-50"
      >
        {busy ? status : "摄取"}
      </button>
      {error && <p className="text-red-600 text-sm">{error}</p>}
      {!error && status && <p className="text-gray-600 text-sm">{status}</p>}
    </div>
  )
}
