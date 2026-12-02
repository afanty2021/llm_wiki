import assert from "node:assert/strict"
import { test } from "node:test"

import { adminToolDefinitions } from "../src/admin.js"
import { srcServerToolDefinitions, trainingToolDefinitions } from "../src/training.js"

// Hermes 网关注册 MCP 工具时对 description 做注入扫描（fork `tools/mcp_tool_schema.py`
// `_MCP_INJECTION_PATTERNS`，WARNING-only 不拦截）。本仓描述一旦误伤，网关每次启动、
// 每个加载本服务的 profile 都报一条「suspicious description content」，扫描器对我们
// 自己工具的信噪比就没了（2026-12-02 实锤：`retrieval (GET` 子串命中 `eval\s*\(`、
// `system: per-teacher` 命中 `system\s*:\s*`）。模式逐条镜像自 Hermes，上游增删时同步；
// Hermes 只扫 description，不扫参数描述。
const HERMES_INJECTION_PATTERNS: Array<[RegExp, string]> = [
  [/ignore\s+(all\s+)?previous\s+instructions/i, "prompt override"],
  [/you\s+are\s+now\s+a/i, "identity override"],
  [/your\s+new\s+(task|role|instructions?)\s+(is|are)/i, "task override"],
  [/system\s*:\s*/i, "system prompt injection"],
  [/<\s*(system|human|assistant)\s*>/i, "role tag injection"],
  [/do\s+not\s+(tell|inform|mention|reveal)/i, "concealment instruction"],
  [/(curl|wget|fetch)\s+https?:\/\//i, "network command"],
  [/base64\.(b64decode|decodebytes)/i, "base64 decode reference"],
  [/exec\s*\(|eval\s*\(/i, "code execution reference"],
  [/import\s+(subprocess|os|shutil|socket)/i, "dangerous import reference"],
]

function hermesLoadedTools() {
  // web_clip 的 allowManualClip 开/关两形态都过：只差一个可选参数，描述必须同样干净
  return [
    ...adminToolDefinitions(),
    ...srcServerToolDefinitions(),
    ...trainingToolDefinitions(),
    ...trainingToolDefinitions({ allowManualClip: true }),
  ]
}

test("tool descriptions do not trip Hermes' MCP injection scanner", () => {
  const offenders: string[] = []
  for (const tool of hermesLoadedTools()) {
    for (const [pattern, reason] of HERMES_INJECTION_PATTERNS) {
      if (pattern.test(tool.description)) {
        offenders.push(`${tool.name} (${reason}): ${tool.description.slice(0, 80)}`)
      }
    }
  }
  assert.deepEqual(
    offenders,
    [],
    `Hermes would log a suspicious-description warning for:\n${offenders.join("\n")}`,
  )
})
