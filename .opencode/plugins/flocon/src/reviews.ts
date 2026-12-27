/**
 * The independent reviewer's verdicts, by commit. A merge needs a PASS recorded here for the exact head.
 *
 * The record is written by the plugin when a reviewer session calls `flocon_verdict`, never by the conductor: agents share
 * one forge account, so a verdict posted as a comment proves nothing about who gave it. The commit is the one the harness
 * read at dispatch and again at the verdict, not one that a model wrote. Losing the file loses the verdicts, and the PR is
 * reviewed again.
 */
import type { Child } from "./lanes.ts"
import { readJson, writeJson } from "./store.ts"
import { REVIEWER } from "./config.ts"

export const REVIEWS_FILE = "reviews.json"
const KEEP = 500
const SHA = /^[0-9a-f]{40}$/

export type Verdict = "PASS" | "FIX"

export interface ReviewRecord {
  sha: string
  verdict: Verdict
  issue: number
  sessionID: string
  model?: string
  at: number
}

/** The newest verdict of each commit: a later FIX on the same commit takes a PASS back. */
export type Reviews = ReadonlyMap<string, ReviewRecord>

/** A missing or unreadable file is an empty record: nothing in it passes, so nothing merges. */
export async function readReviews(stateDir: string): Promise<Reviews> {
  const saved = await readJson(stateDir, REVIEWS_FILE)
  const reviews = new Map<string, ReviewRecord>()
  if (!Array.isArray(saved)) return reviews
  for (const r of saved as Partial<ReviewRecord>[]) {
    if (typeof r?.sha !== "string" || !SHA.test(r.sha) || typeof r.sessionID !== "string" || typeof r.issue !== "number" || typeof r.at !== "number") continue
    // Anything that is not exactly PASS holds the merge.
    reviews.set(r.sha, { ...(r as ReviewRecord), verdict: r.verdict === "PASS" ? "PASS" : "FIX" })
  }
  return reviews
}

export interface VerdictInput {
  agent: string
  sessionID: string
  lane: Child | undefined
  verdict: string
  /** What git says about the lane's worktree now. */
  head: string | undefined
  clean: boolean | undefined
}

/** Whether this verdict may be recorded, and for which commit. */
export function judge(input: VerdictInput): { record: Omit<ReviewRecord, "at"> } | { refused: string } {
  const { lane, verdict, head } = input
  if (input.agent !== REVIEWER || lane?.agent !== REVIEWER) return { refused: "only a dispatched reviewer records a verdict" }
  if (verdict !== "PASS" && verdict !== "FIX") return { refused: "verdict must be PASS or FIX" }
  if (lane.issue === undefined || lane.worktree === undefined) return { refused: "the dispatch named no ISSUE and WORKTREE, so the verdict belongs to no branch" }
  if (head === undefined || !SHA.test(head) || input.clean === undefined) return { refused: "git could not read the worktree" }
  if (!input.clean) return { refused: "the worktree has uncommitted changes, so no commit holds what was reviewed. A verdict on uncommitted work goes in the report only" }
  if (lane.reviewing !== head) return { refused: `the worktree moved during the review (dispatched at ${lane.reviewing ?? "an unknown commit"}, now ${head}). Ask for a new review` }
  return { record: { sha: head, verdict, issue: lane.issue, sessionID: input.sessionID, model: lane.model } }
}

export async function saveReview(stateDir: string, record: ReviewRecord): Promise<void> {
  const reviews = new Map(await readReviews(stateDir))
  reviews.delete(record.sha)
  reviews.set(record.sha, record)
  await writeJson(stateDir, REVIEWS_FILE, [...reviews.values()].slice(-KEEP))
}

