/**
 * What the conductor can act on now without a human, as items with stable keys: the same state gives the same keys, so a
 * repeated reconciliation or a restart gives the ledger nothing new to deliver.
 *
 *  merge:#pr@sha           the head passed its checks and its review, and was approved if it had to be
 *  fix:#pr@sha:why         red checks, a conflict, or a FIX verdict on the head
 *  review:#pr@sha          green, but the reviewer gave no verdict for this head
 *  feedback:#pr@c<id>      a human wrote on the PR and no agent answered
 *  answer:#n@c<id>         a human answered on an issue where an agent had spoken
 *  release:#n              an issue of the earliest open milestone that nobody released yet: the conductor releases it
 *  plan:#n                 a released epic, to split into tasks
 *  ready:#n                a released issue with closed blockers, and a free lane
 *  unblocked:#n            an issue labelled blocked whose blockers are all closed
 *  resume:#n@<start>       a session was working on #n when the server stopped
 *  stalled:#n@<since>      an active issue with no session, no PR and no change for STALL_AFTER_MS
 *
 * Trust comes first: an issue or PR by anyone outside APPROVERS produces no item, and neither does an issue labelled
 * `human`, except when the human it waits for has answered on it.
 */
import { LABEL_HUMAN, LABELS, STALL_AFTER_MS } from "./config.ts"
import type { Issue, Milestone, Pull, Snapshot } from "./forge.ts"
import type { Reviews } from "./reviews.ts"
import { isTrusted, pendingHuman, voice } from "./trust.ts"
import { pendingFeedback, verdict } from "./verdict.ts"

export interface Item {
  key: string
  summary: string
  /** Final for its key once a conductor turn that received it has succeeded (a stall); see ledger.ts. */
  once?: boolean
}

export interface WorkInput {
  snapshot: Snapshot
  reviews: Reviews
  writersFree: number
  /** Issues with a running or reserved child. */
  busyIssues: ReadonlySet<number>
  /** Issue → sessions that were running when the previous server stopped. */
  interrupted: ReadonlyMap<number, string[]>
  /** Issue → the last time one of its sessions started or stopped. */
  activity: ReadonlyMap<number, number>
  now: number
  serverStart: number
}

const has = (i: { labels: string[] }, label: string) => i.labels.includes(label)

/** Whether agents may work on this issue at all. */
export const isWorkable = (issue: Issue, approvers: readonly string[]): boolean => isTrusted(issue.author, approvers) && !has(issue, LABEL_HUMAN)

const STARTED = [LABELS.active, LABELS.review, LABELS.blocked]
const released = (issue: Issue) => has(issue, LABELS.ready) && !STARTED.some((l) => has(issue, l))

/**
 * The order the owner plans milestones in: a dated one by its date, before the undated ones, which go by creation. The
 * owner's roadmap is the only thing that orders releases, so the conductor never guesses from the numbers.
 */
export const milestoneOrder = (a: Milestone, b: Milestone): number => {
  if ((a.due === undefined) !== (b.due === undefined)) return a.due === undefined ? 1 : -1
  return (a.due ?? 0) - (b.due ?? 0) || a.created - b.created || a.id - b.id
}

/**
 * Issues of open milestones that nobody released yet, from the earliest milestone that still has one. The conductor
 * releases them itself, one milestone at a time; the owner releases the others.
 */
function releases(snapshot: Snapshot, approvers: readonly string[]): Item[] {
  const waiting = snapshot.issues.flatMap((issue) => {
    const milestone = issue.milestone
    const unreleased = ![LABELS.ready, ...STARTED].some((l) => has(issue, l))
    return milestone?.open && isWorkable(issue, approvers) && unreleased ? [{ issue, milestone }] : []
  })
  const first = waiting.reduce<Milestone | undefined>((best, w) => (best === undefined || milestoneOrder(w.milestone, best) < 0 ? w.milestone : best), undefined)
  return waiting
    .filter((w) => w.milestone.id === first?.id)
    .sort((a, b) => a.issue.number - b.issue.number)
    .map(({ issue, milestone }) => ({
      key: `release:#${issue.number}`,
      summary: `#${issue.number} "${issue.title}" is in open milestone "${milestone.title}" and nobody released it. Before you release it, flocon_read it, its discussion, and every issue it refers to or depends on. If one of them decides the owner's decisions (the image format and compression inside images, a licence, a stable release, a tag), do not release it: open a separate ${LABEL_HUMAN} question, depend on it, and label this issue ${LABELS.blocked}. Otherwise label it ${LABELS.ready}. Either way, remove ${LABELS.triage} if it has it.`,
    }))
}

/** The order released issues start in: the owner's milestone order, then by number; an issue in no milestone comes last. */
const admissionOrder = (a: Issue, b: Issue): number => {
  if (a.milestone && b.milestone) return milestoneOrder(a.milestone, b.milestone) || a.number - b.number
  if (a.milestone || b.milestone) return a.milestone ? -1 : 1
  return a.number - b.number
}

/** The issues whose blockers a snapshot must read: the ones a decision depends on. */
export const needsBlockers = (issue: Issue): boolean => !has(issue, LABEL_HUMAN) && (has(issue, LABELS.ready) || has(issue, LABELS.blocked))

/** Unreadable blockers count as open. */
const unblocked = (issue: Issue): boolean => issue.blockedBy !== undefined && issue.blockedBy.every((b) => !b.open)

/** The issues a PR works on: the ones its body closes, and the one its branch `<n>-<slug>` names. */
export function issuesOf(pull: Pull): number[] {
  const numbers = [...pull.body.matchAll(/\b(?:close[sd]?|fix(?:e[sd])?|resolve[sd]?)\s+#(\d+)\b/gi)].map((m) => Number(m[1]))
  const branch = /^(\d+)-/.exec(pull.head)?.[1]
  return [...new Set(branch ? [...numbers, Number(branch)] : numbers)]
}

/** The human comment on an issue that an agent still has to act on: only where an agent took part before. */
export function pendingAnswer(issue: Issue, approvers: readonly string[]) {
  const involved = [issue, ...issue.comments].some((t) => voice(t, approvers) === "agent")
  return involved ? pendingHuman(issue.comments, approvers) : undefined
}

/**
 * Active issues that nothing works on, with the time they were last active. The silence is measured from what survives a
 * restart (the forge's update time, the lanes file), so a restart in the middle does not reset it.
 */
function idle(input: WorkInput): { issue: Issue; since: number }[] {
  const { snapshot, busyIssues, interrupted, activity } = input
  const pulled = new Set(trustedPulls(snapshot).flatMap(issuesOf))
  return snapshot.issues.flatMap((issue) => {
    const n = issue.number
    if (!isWorkable(issue, snapshot.approvers) || has(issue, LABELS.epic)) return []
    if (!has(issue, LABELS.active) || has(issue, LABELS.review) || has(issue, LABELS.blocked)) return []
    if (busyIssues.has(n) || pulled.has(n) || interrupted.has(n)) return []
    return [{ issue, since: Math.max(issue.updatedAt, activity.get(n) ?? 0) }]
  })
}

/** When the next idle issue reaches the threshold: the autopilot wakes then instead of at its backed-off reconciliation. */
export function stallWakeAt(input: WorkInput): number | undefined {
  const due = idle(input).map(({ since }) => since + STALL_AFTER_MS).filter((at) => at > input.now)
  return due.length ? Math.min(...due) : undefined
}

/** Anyone can open a PR that says `Closes #12`: only a trusted one may tie up an issue. */
const trustedPulls = (snapshot: Snapshot) => snapshot.pulls.filter((p) => isTrusted(p.author, snapshot.approvers))

function pullItems(pull: Pull, input: WorkInput): Item[] {
  const { snapshot, reviews, busyIssues, now } = input
  const v = verdict(pull, { approvers: snapshot.approvers, reviews, now })
  const name = `PR #${pull.number}`
  if (v.kind === "merge") {
    const by = v.approvedBy ? `, approved by ${v.approvedBy}` : ""
    return [{ key: `merge:#${pull.number}@${pull.headSha}`, summary: `${name} passed its checks and its review${by}: run \`bin/merge-pr ${pull.number} ${pull.headSha}\`.` }]
  }
  if (issuesOf(pull).some((n) => busyIssues.has(n)) || has(pull, LABEL_HUMAN)) return []
  const items: Item[] = []
  if (v.kind === "fix") items.push({ key: `fix:#${pull.number}@${pull.headSha.slice(0, 12)}:${v.why}`, summary: `${name} (${pull.head}): ${v.why}. Resume its writer with the details.` })
  if (v.kind === "review") items.push({ key: `review:#${pull.number}@${pull.headSha}`, summary: `${name} (${pull.head}): ${v.why}. Dispatch a reviewer on the whole branch at that commit.` })
  const feedback = pendingFeedback(pull, snapshot.approvers)
  if (feedback) items.push({ key: `feedback:#${pull.number}@c${feedback.id}`, summary: `${name}: feedback from ${feedback.author}. Read it with flocon_read, then resume the writer or reply.` })
  return items
}

export function actionable(input: WorkInput): Item[] {
  const { snapshot, busyIssues, interrupted, writersFree } = input
  const { approvers } = snapshot
  const pulls = trustedPulls(snapshot)
  const pulled = new Set(pulls.flatMap(issuesOf))
  const items = pulls.flatMap((pull) => pullItems(pull, input))
  items.push(...releases(snapshot, approvers))
  const admitted: Issue[] = []

  for (const issue of snapshot.issues) {
    const n = issue.number
    const name = `#${n} "${issue.title}"`
    if (!isTrusted(issue.author, approvers)) continue

    const answer = pendingAnswer(issue, approvers)
    if (answer) items.push({ key: `answer:#${n}@c${answer.id}`, summary: `${name}: ${answer.author} wrote after the last agent comment. Read it with flocon_read and apply it${has(issue, LABEL_HUMAN) ? "; if it settles the question, close this issue" : ""}.` })
    if (!isWorkable(issue, approvers)) continue

    const sessions = interrupted.get(n)
    if (sessions && !busyIssues.has(n)) {
      items.push({ key: `resume:#${n}@${input.serverStart}`, summary: `${name}: the server restarted while ${sessions.join(", ")} worked on it. Resume that session by sessionID.` })
    }
    if (busyIssues.has(n) || pulled.has(n)) continue
    if (has(issue, LABELS.blocked) && issue.blockedBy?.length && unblocked(issue)) {
      items.push({ key: `unblocked:#${n}`, summary: `${name} is labelled ${LABELS.blocked} but all its blockers are closed: apply what they settled, then relabel it.` })
    }
    if (!released(issue) || !unblocked(issue)) continue
    if (has(issue, LABELS.epic)) items.push({ key: `plan:#${n}`, summary: `${name} is a released epic: split it into task issues with their blockers, then label it ${LABELS.active}.` })
    else if (writersFree > 0) admitted.push(issue)
  }
  items.push(
    ...admitted.sort(admissionOrder).map((issue) => ({ key: `ready:#${issue.number}`, summary: `#${issue.number} "${issue.title}" is released and unblocked (${writersFree} lane(s) free).` })),
  )

  for (const { issue, since } of idle(input)) {
    if (input.now - since < STALL_AFTER_MS) continue
    items.push({
      key: `stalled:#${issue.number}@${since}`,
      once: true,
      summary: `#${issue.number} "${issue.title}" is ${LABELS.active}, but no session works on it, it has no PR and nothing changed for ${Math.round(STALL_AFTER_MS / 60_000)} minutes. Look at its worktree and last verdict and continue from there, or label it ${LABELS.blocked} if it waits. Do not comment only to say it still waits: that counts as activity and raises this again.`,
    })
  }
  return items
}
