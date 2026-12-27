/**
 * Reads from the forge (Forgejo's REST API), through `.opencode/bin/forge-api`.
 *
 * Every read fails closed. A command that fails, output that is not JSON, or a shape this file does not know gives
 * `undefined`, and callers read that as "nothing can be decided", never as "nothing there".
 *
 * What the server does, checked against 14.0.5:
 *  - lists return at most 50 items a page, whatever `limit` says; the comments of one issue are the exception, they come
 *    in one reply and ignore `limit` and `page`;
 *  - `/issues/<n>` also answers for a PR, with `pull_request` set;
 *  - a deleted account comes back as the login `Ghost`, or as a null user;
 *  - `statuses` of a commit with no check is null;
 *  - `draft` follows the `WIP: ` title prefix, and a draft is never `mergeable`.
 */
import { APPROVERS_PATH, BASE_BRANCH, REPO } from "./config.ts"
import { isTrusted, parseApprovers } from "./trust.ts"

export type Run = (cmd: string, args: string[]) => Promise<string | undefined>

export interface Comment {
  id: number
  author: string
  createdAt: number
  body: string
}

/** A native review. Agents never submit one, so its author is always a human. */
export interface Review extends Comment {
  state: string
  /** An official change request that is neither dismissed nor made stale by a push. */
  holds: boolean
}

/** A milestone as an issue carries it. `due` is set only when the owner gave a date. */
export interface Milestone {
  id: number
  title: string
  open: boolean
  created: number
  due?: number
}

export interface Issue {
  number: number
  title: string
  author: string
  body: string
  state: string
  labels: string[]
  updatedAt: number
  isPull: boolean
  commentCount: number
  /** Empty for an untrusted issue: its discussion is not read at all. */
  comments: Comment[]
  /** Undefined when unreadable: the issue then counts as blocked. Read only for a released issue. */
  blockedBy?: { number: number; open: boolean }[]
  milestone?: Milestone
}

export type Checks = "passed" | "failed" | "running" | "none"

export interface Pull {
  number: number
  title: string
  author: string
  body: string
  state: string
  merged: boolean
  draft: boolean
  base: string
  head: string
  headSha: string
  fromFork: boolean
  mergeable: boolean
  labels: string[]
  updatedAt: number
  checks: Checks
  /** Every path the PR touches, old names of renames included. Undefined when unreadable. */
  files?: string[]
  comments: Comment[]
  reviews: Review[]
}

export interface Snapshot {
  approvers: string[]
  issues: Issue[]
  pulls: Pull[]
}

const API = `/repos/${REPO}`
const PAGE = 50
/** A list longer than this is unreadable here, never silently cut. */
const MAX_PAGES = 20
const CONCURRENCY = 4

type Json = Record<string, unknown>
const isRecord = (v: unknown): v is Json => typeof v === "object" && v !== null && !Array.isArray(v)

class Shape extends Error {}
const str = (v: unknown, what: string): string => {
  if (typeof v !== "string") throw new Shape(what)
  return v
}
const num = (v: unknown, what: string): number => {
  if (typeof v !== "number") throw new Shape(what)
  return v
}
const bool = (v: unknown, what: string): boolean => {
  if (typeof v !== "boolean") throw new Shape(what)
  return v
}
const time = (v: unknown, what: string): number => {
  const t = Date.parse(str(v, what))
  if (Number.isNaN(t)) throw new Shape(what)
  return t
}
const record = (v: unknown, what: string): Json => {
  if (!isRecord(v)) throw new Shape(what)
  return v
}
/** A deleted account has no login; the empty author is trusted by nobody. */
const login = (v: unknown): string => (isRecord(v) && typeof v.login === "string" ? v.login : "")
const labelNames = (v: unknown): string[] => {
  if (v === null || v === undefined) return []
  if (!Array.isArray(v)) throw new Shape("labels")
  return v.map((l) => str(record(l, "label").name, "label name"))
}

function parsed<T>(read: () => T): T | undefined {
  try {
    return read()
  } catch (error) {
    if (error instanceof Shape) return undefined
    throw error
  }
}

function toComment(v: unknown): Comment {
  const c = record(v, "comment")
  return { id: num(c.id, "comment id"), author: login(c.user), createdAt: time(c.created_at, "comment time"), body: str(c.body, "comment body") }
}

function toReview(v: unknown): Review {
  const r = record(v, "review")
  const state = str(r.state, "review state")
  return {
    id: num(r.id, "review id"),
    author: login(r.user),
    createdAt: time(r.submitted_at, "review time"),
    body: typeof r.body === "string" ? r.body : "",
    state,
    holds: state === "REQUEST_CHANGES" && !bool(r.dismissed, "review dismissed") && !bool(r.stale, "review stale"),
  }
}

function toMilestone(v: unknown): Milestone | undefined {
  if (v === null || v === undefined) return undefined
  const m = record(v, "milestone")
  return {
    id: num(m.id, "milestone id"),
    title: str(m.title, "milestone title"),
    open: str(m.state, "milestone state") === "open",
    created: time(m.created_at, "milestone creation time"),
    due: typeof m.due_on === "string" ? time(m.due_on, "milestone due date") : undefined,
  }
}

function toIssue(v: unknown): Issue {
  const i = record(v, "issue")
  return {
    number: num(i.number, "issue number"),
    title: str(i.title, "issue title"),
    author: login(i.user),
    body: typeof i.body === "string" ? i.body : "",
    state: str(i.state, "issue state"),
    labels: labelNames(i.labels),
    updatedAt: time(i.updated_at, "issue update time"),
    isPull: isRecord(i.pull_request),
    commentCount: num(i.comments, "comment count"),
    comments: [],
    milestone: toMilestone(i.milestone),
  }
}

function toPull(v: unknown): Pull {
  const p = record(v, "pull")
  const base = record(p.base, "pull base")
  const head = record(p.head, "pull head")
  const headSha = str(head.sha, "pull head sha").toLowerCase()
  if (!/^[0-9a-f]{40}$/.test(headSha)) throw new Shape("pull head sha")
  return {
    number: num(p.number, "pull number"),
    title: str(p.title, "pull title"),
    author: login(p.user),
    body: typeof p.body === "string" ? p.body : "",
    state: str(p.state, "pull state"),
    merged: p.merged === true,
    draft: bool(p.draft, "pull draft"),
    base: str(base.ref, "pull base ref"),
    head: str(head.ref, "pull head ref"),
    headSha,
    fromFork: num(base.repo_id, "pull base repo") !== head.repo_id,
    mergeable: p.mergeable === true,
    labels: labelNames(p.labels),
    updatedAt: time(p.updated_at, "pull update time"),
    checks: "none",
    comments: [],
    reviews: [],
  }
}

/** Passed only when at least one check ran and every one of them succeeded; an unknown state never counts as passed. */
export function parseChecks(v: unknown): Checks | undefined {
  return parsed(() => {
    const s = record(v, "status")
    if (s.statuses === null) return "none"
    if (!Array.isArray(s.statuses)) throw new Shape("statuses")
    const states = s.statuses.map((c) => str(record(c, "check").status, "check status"))
    if (num(s.total_count, "check count") > states.length) throw new Shape("more checks than one page")
    if (states.length === 0) return "none"
    if (states.some((c) => c === "failure" || c === "error" || c === "warning")) return "failed"
    return states.every((c) => c === "success") && s.state === "success" ? "passed" : "running"
  })
}

async function mapLimited<T, R>(items: readonly T[], fn: (item: T) => Promise<R>): Promise<R[]> {
  const results: R[] = []
  let next = 0
  const worker = async () => {
    while (next < items.length) {
      const i = next++
      results[i] = await fn(items[i] as T)
    }
  }
  await Promise.all(Array.from({ length: Math.min(CONCURRENCY, items.length) }, worker))
  return results
}

export class Forge {
  /** Comments by issue, kept until the issue changes: a reconciliation then costs one request per changed issue. */
  private readonly cache = new Map<number, { key: string; comments: Comment[] }>()

  /** `api` is the path of forge-api. */
  constructor(
    private readonly run: Run,
    private readonly api: string,
  ) {}

  private async get(path: string): Promise<unknown> {
    const raw = await this.run(this.api, [path])
    if (raw === undefined) return undefined
    try {
      return JSON.parse(raw)
    } catch {
      return undefined
    }
  }

  private async list(path: string): Promise<unknown[] | undefined> {
    const joiner = path.includes("?") ? "&" : "?"
    const items: unknown[] = []
    for (let page = 1; page <= MAX_PAGES; page++) {
      const body = await this.get(`${path}${joiner}limit=${PAGE}&page=${page}`)
      if (!Array.isArray(body)) return undefined
      items.push(...body)
      if (body.length < PAGE) return items
    }
    return undefined
  }

  /** The trusted logins, as of the base branch. An empty or missing file is unreadable: it would trust nobody or anybody. */
  async approvers(): Promise<string[] | undefined> {
    const file = await this.get(`${API}/contents/${APPROVERS_PATH}?ref=${BASE_BRANCH}`)
    if (!isRecord(file) || file.encoding !== "base64" || typeof file.content !== "string") return undefined
    const logins = parseApprovers(Buffer.from(file.content, "base64").toString("utf8"))
    return logins.length ? logins : undefined
  }

  private async comments(number: number): Promise<Comment[] | undefined> {
    const body = await this.get(`${API}/issues/${number}/comments`)
    return Array.isArray(body) ? parsed(() => body.map(toComment)) : undefined
  }

  private async issueComments(issue: Issue): Promise<Comment[] | undefined> {
    const key = `${issue.updatedAt}/${issue.commentCount}`
    const known = this.cache.get(issue.number)
    if (known?.key === key) return known.comments
    const comments = issue.commentCount === 0 ? [] : await this.comments(issue.number)
    if (comments) this.cache.set(issue.number, { key, comments })
    return comments
  }

  private async blockers(number: number): Promise<Issue["blockedBy"]> {
    const list = await this.list(`${API}/issues/${number}/dependencies`)
    return list && parsed(() => list.map(toIssue).map((b) => ({ number: b.number, open: b.state !== "closed" })))
  }

  /** One issue or PR as an issue, with its discussion when the author is trusted. */
  async issue(number: number, approvers: readonly string[]): Promise<Issue | undefined> {
    const body = await this.get(`${API}/issues/${number}`)
    const issue = parsed(() => toIssue(body))
    if (!issue || issue.number !== number) return undefined
    if (!isTrusted(issue.author, approvers)) return issue
    const comments = await this.comments(number)
    return comments && { ...issue, comments }
  }

  /** Adds what a decision about a trusted PR needs. An untrusted PR stays as listed: nothing about it is decided. */
  private async complete(pull: Pull, approvers: readonly string[]): Promise<Pull | undefined> {
    if (!isTrusted(pull.author, approvers)) return pull
    const [status, files, comments, reviews] = await Promise.all([
      this.get(`${API}/commits/${pull.headSha}/status?limit=${PAGE}`),
      this.list(`${API}/pulls/${pull.number}/files`),
      this.comments(pull.number),
      this.list(`${API}/pulls/${pull.number}/reviews`),
    ])
    const checks = parseChecks(status)
    const parsedReviews = reviews && parsed(() => reviews.map(toReview))
    if (!checks || !comments || !parsedReviews) return undefined
    const paths = files && parsed(() => files.flatMap((f) => touched(record(f, "file"))))
    return { ...pull, checks, files: paths, comments, reviews: parsedReviews }
  }

  async pull(number: number, approvers: readonly string[]): Promise<Pull | undefined> {
    const body = await this.get(`${API}/pulls/${number}`)
    const pull = parsed(() => toPull(body))
    return pull && pull.number === number ? this.complete(pull, approvers) : undefined
  }

  /** Every open issue and PR. One unreadable part makes the whole snapshot unreadable, blockers and file lists excepted. */
  async snapshot(needsBlockers: (issue: Issue) => boolean): Promise<Snapshot | undefined> {
    const [approvers, issueList, pullList] = await Promise.all([
      this.approvers(),
      this.list(`${API}/issues?state=open&type=issues`),
      this.list(`${API}/pulls?state=open`),
    ])
    if (!approvers || !issueList || !pullList) return undefined
    const issues = parsed(() => issueList.map(toIssue).filter((i) => !i.isPull && i.state === "open"))
    const pulls = parsed(() => pullList.map(toPull).filter((p) => p.state === "open"))
    if (!issues || !pulls) return undefined

    const fullIssues = await mapLimited(issues, async (issue): Promise<Issue | undefined> => {
      if (!isTrusted(issue.author, approvers)) return issue
      const [comments, blockedBy] = await Promise.all([this.issueComments(issue), needsBlockers(issue) ? this.blockers(issue.number) : undefined])
      return comments && { ...issue, comments, blockedBy }
    })
    const fullPulls = await mapLimited(pulls, (pull) => this.complete(pull, approvers))
    if (fullIssues.includes(undefined) || fullPulls.includes(undefined)) return undefined
    const open = new Set(issues.map((i) => i.number))
    for (const number of this.cache.keys()) if (!open.has(number)) this.cache.delete(number)
    return { approvers, issues: fullIssues as Issue[], pulls: fullPulls as Pull[] }
  }
}

function touched(file: Json): string[] {
  const name = str(file.filename, "file name")
  return typeof file.previous_filename === "string" && file.previous_filename !== "" ? [name, file.previous_filename] : [name]
}
