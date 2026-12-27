/** The few names and numbers the harness depends on. Everything else comes from the forge or from OpenCode events. */
export const REPO = "OffworldNexus/flocon"
export const FORGE_HOST = "forge.offworld.nexus"
export const FORGE_URL = `https://${FORGE_HOST}/${REPO}`
export const BASE_BRANCH = "develop"
export const PROTECTED_BRANCHES: ReadonlySet<string> = new Set(["develop", "main", "master"])
/** Who is trusted. Read from the base branch on the forge, never from a checkout or a PR branch. */
export const APPROVERS_PATH = ".forgejo/APPROVERS"

/** Agent names, as in `.opencode/agents/<name>.md`. */
export const CONDUCTOR = "conductor"
export const IMPLEMENTER = "implementer"
export const REVIEWER = "reviewer"
export const EXPERT = "expert"

/**
 * The model of each role. The agent files must say the same (lint.ts). Writers start on the cheapest model and climb only
 * when a correction did not remove the same defect: Haiku, then Sonnet in a new session, then the expert.
 */
export const MODEL_OF: Readonly<Record<string, string>> = {
  [CONDUCTOR]: "claude-agent/sonnet#high",
  [IMPLEMENTER]: "claude-agent/haiku#high",
  [REVIEWER]: "claude-agent/sonnet#high",
  [EXPERT]: "claude-agent/opus#high",
}
/** The one model a dispatch may force, to escalate an implementer. A session keeps its model, so this is a new session. */
export const ESCALATION_MODEL = "claude-agent/sonnet#high"

/** Agents that write code in a worktree. Each running one occupies a lane. */
export const WRITERS: ReadonlySet<string> = new Set([IMPLEMENTER, EXPERT])
/** Agents that only read and report. */
export const READERS: ReadonlySet<string> = new Set([REVIEWER])
/** `explore` is OpenCode's built-in read-only searcher. */
export const DISPATCHABLE: ReadonlySet<string> = new Set([IMPLEMENTER, REVIEWER, EXPERT, "explore"])

/** The machine is shared: these bounds are about its load, not about how much work could be parallel. */
export const MAX_WRITERS = 2
export const MAX_READERS = 2

/** On its own line in every body and comment an agent writes: agents and the owner share one forge account. */
export const AGENT_MARKER = "<!-- agent -->"

export const LABEL_HUMAN = "human"
export const LABEL_NEEDS_APPROVAL = "needs-approval"
/** Labels only a human takes off: each one is a hold a human placed, or that waits for one. */
export const HUMAN_ONLY_LABELS: ReadonlySet<string> = new Set([LABEL_HUMAN, LABEL_NEEDS_APPROVAL])
export const LABELS = {
  epic: "kind:epic",
  triage: "status:triage",
  ready: "status:ready",
  active: "status:active",
  review: "status:review",
  blocked: "status:blocked",
} as const

/** Deliveries of one unchanged item before it is parked (shown in status, not sent again), and the wait between them. */
export const MAX_SENDS = 3
export const RESEND_AFTER_MS = [15 * 60_000, 60 * 60_000]

/** Reconciliation with the forge: the first delay, and the ceiling it doubles towards while nothing changes. */
export const POLL_MIN_MS = 60_000
export const POLL_MAX_MS = 10 * 60_000
/**
 * An active issue with no running session, no open PR and no change for this long is stalled. Longer than a conductor
 * turn between two dispatches (seconds to a few minutes), so that a normal hand-over is not reported.
 */
export const STALL_AFTER_MS = 15 * 60_000
/**
 * The forge says `mergeable: false` both for a conflict and while it still computes the answer. A PR that changed less
 * than this ago is therefore not reported as conflicting.
 */
export const MERGEABLE_SETTLE_MS = 2 * 60_000
/** Lets a conductor turn that just ended settle (a child's report may be waking it) before deciding. */
export const SETTLE_MS = 5_000
/** A conductor turn starting this soon after our prompt or a child's end was not started by a human. */
export const OWN_START_WINDOW_MS = 15_000
/** Every external command and OpenCode call is bounded. forge-api may need two requests of 20 s and one fj call. */
export const COMMAND_TIMEOUT_MS = 60_000
export const PROMPT_TIMEOUT_MS = 30_000
