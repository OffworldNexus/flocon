/**
 * Whether a PR may be merged now. Shared by the autopilot (what to wake the conductor for) and bin/merge-pr (what to refuse).
 *
 * Every PR needs passed checks and the independent reviewer's PASS, both for the exact head. A PR that changes the harness,
 * the data model or the release, or that carries `needs-approval`, also needs an approver's `/approve <head sha>` comment:
 * agents can change what guards them, or what the data is, only with a human looking. An approval names a commit, so a
 * push makes it void.
 */
import { BASE_BRANCH, LABEL_HUMAN, LABEL_NEEDS_APPROVAL, MERGEABLE_SETTLE_MS } from "./config.ts"
import type { Comment, Pull } from "./forge.ts"
import type { Reviews } from "./reviews.ts"
import { isTrusted, pendingHuman, voice } from "./trust.ts"

const APPROVE_LINE = /^\s*\/approve\s+([0-9a-f]{40})\s*$/im

/**
 * Files that steer or bound the agents. Beyond the harness itself, this covers the other files coding agents load as
 * instructions or configuration, wherever they are: adding one is a way to change the rules without touching `.opencode/`.
 */
const PROTECTED: readonly RegExp[] = [
  /^\.opencode\//,
  /^bin\//,
  /^\.forgejo\//,
  /(^|\/)(AGENTS|CLAUDE)\.md$/,
  /(^|\/)opencode\.jsonc?$/,
  /(^|\/)\.(claude|agents|opencode)\//,
]
/**
 * The data model. Its schema changes only with the owner's agreement (AGENTS.md). The forge lists the old name of a rename
 * as well as the new one, and a deletion under its own path, so moving or deleting the file is caught too.
 */
const DATA_MODEL: readonly RegExp[] = [/^src\/store\/schema\.rs$/]
export const isProtectedPath = (path: string): boolean => [...PROTECTED, ...DATA_MODEL].some((p) => p.test(path))

/** Why a human must approve this PR, or undefined when none has to. An unreadable file list needs one. */
export function approvalReason(pull: Pull): string | undefined {
  if (pull.labels.includes(LABEL_NEEDS_APPROVAL)) return `it is labelled ${LABEL_NEEDS_APPROVAL}`
  if (pull.head.startsWith("release/")) return "it is a release"
  if (pull.files === undefined) return "its file list could not be read"
  const path = pull.files.find(isProtectedPath)
  return path && `it changes ${path}`
}

/** Approvals are not feedback, everything else a human writes on the PR is. */
function humanTexts(pull: Pull, approvers: readonly string[]): Comment[] {
  return [
    ...pull.comments.filter((c) => !(voice(c, approvers) === "human" && APPROVE_LINE.test(c.body))),
    ...pull.reviews.filter((r) => r.state !== "PENDING" && r.state !== "APPROVED"),
  ]
}

/** The newest human feedback that no agent has answered since. */
export const pendingFeedback = (pull: Pull, approvers: readonly string[]): Comment | undefined => pendingHuman(humanTexts(pull, approvers), approvers)

/** The approval of the current head. Feedback written after it takes it back, answered or not. */
export function approvalOf(pull: Pull, approvers: readonly string[]): Comment | undefined {
  const lastFeedback = Math.max(0, ...humanTexts(pull, approvers).filter((c) => voice(c, approvers) === "human").map((c) => c.createdAt))
  return pull.comments
    .filter((c) => voice(c, approvers) === "human" && APPROVE_LINE.exec(c.body)?.[1]?.toLowerCase() === pull.headSha && c.createdAt > lastFeedback)
    .at(-1)
}

export type PullVerdict =
  | { kind: "merge"; approvedBy?: string }
  /** The issue's writer has something to correct. */
  | { kind: "fix"; why: string }
  /** The head has no verdict of the independent reviewer. */
  | { kind: "review"; why: string }
  /** Only a human can move it. */
  | { kind: "approval"; why: string }
  | { kind: "wait"; why: string }

export interface VerdictContext {
  approvers: readonly string[]
  reviews: Reviews
  now: number
}

export function verdict(pull: Pull, { approvers, reviews, now }: VerdictContext): PullVerdict {
  if (!isTrusted(pull.author, approvers)) return { kind: "wait", why: "its author is not an approver" }
  if (pull.fromFork) return { kind: "wait", why: "it comes from a fork" }
  if (pull.labels.includes(LABEL_HUMAN)) return { kind: "wait", why: `it is labelled ${LABEL_HUMAN}` }
  if (pull.base !== BASE_BRANCH) return { kind: "wait", why: `its base is ${pull.base}, not ${BASE_BRANCH}` }
  if (pull.draft) return { kind: "wait", why: "it is a draft" }
  if (pull.checks === "failed") return { kind: "fix", why: "checks failed" }
  if (!pull.mergeable) {
    return now - pull.updatedAt < MERGEABLE_SETTLE_MS ? { kind: "wait", why: "the forge may still be computing mergeability" } : { kind: "fix", why: `not mergeable into ${BASE_BRANCH}` }
  }
  if (pull.checks === "none") return { kind: "wait", why: "no check has reported yet" }
  if (pull.checks === "running") return { kind: "wait", why: "checks are running" }
  if (pull.reviews.some((r) => r.holds && isTrusted(r.author, approvers))) return { kind: "wait", why: "an approver requested changes" }
  if (pendingFeedback(pull, approvers)) return { kind: "wait", why: "human feedback is not handled yet" }
  const review = reviews.get(pull.headSha)
  if (review?.verdict === "FIX") return { kind: "fix", why: "the reviewer asked for changes" }
  if (review?.verdict !== "PASS") return { kind: "review", why: `no reviewer verdict for ${pull.headSha.slice(0, 12)}` }
  const reason = approvalReason(pull)
  if (reason === undefined) return { kind: "merge" }
  const approval = approvalOf(pull, approvers)
  return approval ? { kind: "merge", approvedBy: approval.author } : { kind: "approval", why: reason }
}
