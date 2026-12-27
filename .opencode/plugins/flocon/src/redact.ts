/** What a refusal leaves in the log: enough to understand it, never a document and never a secret. */
import type { Call } from "./policy.ts"

export const LOG_INPUT_LIMIT = 240
/** The most of an input the patterns ever read, so that their cost per call is bounded. */
const INPUT_CAP = 4096

const SECRET_NAME = "[A-Za-z_-]*(?:token|password|secret|api[_-]?key)"
const REDACTIONS: [RegExp, string][] = [
  [/(\/approve\s+)[0-9a-f]{7,64}\b/gi, "$1<redacted>"],
  [/\b(?:gh[pousr]_|github_pat_|sk-)[A-Za-z0-9_-]{8,}/g, "<redacted token>"],
  [/(authorization\s*:\s*["']?)(?:(?:basic|bearer|token|digest)\s+)?[^\s'"]+/gi, "$1<redacted>"],
  [/\bBearer\s+\S+/gi, "Bearer <redacted>"],
  [/((?:^|\s)(?:-u|--user)(?:\s+|=))("[^"]*"|'[^']*'|[^\s'"]+)/g, "$1<redacted>"],
  [/(\b[a-z][a-z0-9+.-]*:\/\/)[^\s/@]+@/gi, "$1<redacted>@"],
  [new RegExp(`("${SECRET_NAME}"\\s*:\\s*)("[^"]*"|[^\\s,}\\]]+)`, "gi"), '$1"<redacted>"'],
  [new RegExp(`(${SECRET_NAME}\\s*[=:]\\s*)("[^"]*"|'[^']*'|\\S+)`, "gi"), "$1<redacted>"],
  [new RegExp(`(--?${SECRET_NAME}\\s+)("[^"]*"|'[^']*'|\\S+)`, "gi"), "$1<redacted>"],
]

export const redact = (text: string): string => REDACTIONS.reduce((t, [pattern, to]) => t.replace(pattern, to), text)

/** Values a log line shows for a tool other than the shell: what a refusal is about, never a body. */
const LOGGED_KEYS = new Set(["path", "filePath", "file_path", "pattern", "include", "agent", "sessionID", "number"])

/** One line. Redaction runs before the cut, so a secret that straddles the limit is redacted whole. */
export function describeInput(call: Call): string {
  const record = (typeof call.input === "object" && call.input !== null ? call.input : {}) as Record<string, unknown>
  let raw: string
  if (call.tool === "shell" && typeof record.command === "string") raw = record.command
  else {
    const kept = Object.entries(record).filter(([k]) => LOGGED_KEYS.has(k))
    const others = Object.keys(record).length - kept.length
    raw = `${JSON.stringify(Object.fromEntries(kept))}${others > 0 ? ` +${others} more` : ""}`
  }
  const clean = redact(raw.slice(0, INPUT_CAP))
  const shown = clean.length > LOG_INPUT_LIMIT ? `${clean.slice(0, LOG_INPUT_LIMIT)}…` : clean
  return `${JSON.stringify(shown)}${raw.length > LOG_INPUT_LIMIT ? ` [${raw.length} chars]` : ""}`
}
