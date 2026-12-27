/**
 * Fakes at the process boundary only: the commands the harness runs (forge-api, forge-merge, git), the clock, timers and
 * OpenCode's prompt call. The forge answers in the shapes of the real server (Forgejo 14.0.5), its limits included.
 */
import { mkdirSync, mkdtempSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { Autopilot, type Deps } from "../src/autopilot.ts"
import { AGENT_MARKER } from "../src/config.ts"
import { type ReviewRecord, saveReview } from "../src/reviews.ts"

export const SHA = "a".repeat(40)
export const NEW_SHA = "b".repeat(40)
export const T0 = Date.parse("2026-01-05T09:00:00Z")
export const MIN = 60_000
export const OWNER = "Xowap"
export const STRANGER = "mallory"

export interface FakeComment {
  id: number
  at: number
  body: string
  author?: string | null
}

export interface FakeMilestone {
  id: number
  title?: string
  open?: boolean
  created?: number
  due?: number
}

export interface FakeIssue {
  number: number
  title?: string
  body?: string
  author?: string | null
  labels?: string[]
  state?: "open" | "closed"
  updatedAt?: number
  comments?: FakeComment[]
  blockedBy?: number[]
  milestone?: FakeMilestone
}

export interface FakePull extends FakeIssue {
  head: string
  sha?: string
  base?: string
  draft?: boolean
  fork?: boolean
  mergeable?: boolean
  merged?: boolean
  checks?: string[] | null
  files?: (string | { from: string; to: string })[]
  reviews?: (FakeComment & { state: string; dismissed?: boolean; stale?: boolean })[]
}

const iso = (t: number) => new Date(t).toISOString()
const user = (login: string | null | undefined) => (login === null ? null : { id: 1, login: login ?? OWNER })
/** The milestone as the forge gives it inside an issue (Forgejo 14.0.5). */
const milestone = (m: FakeMilestone) => ({
  id: m.id,
  title: m.title ?? `Milestone ${m.id}`,
  description: "",
  state: m.open === false ? "closed" : "open",
  open_issues: 0,
  closed_issues: 0,
  created_at: iso(m.created ?? T0),
  updated_at: iso(T0),
  closed_at: null,
  due_on: m.due === undefined ? null : iso(m.due),
})
export const agentSays = (id: number, at: number, text: string): FakeComment => ({ id, at, body: `${AGENT_MARKER}\n${text}` })
export const approve = (id: number, at: number, sha = SHA, author = OWNER): FakeComment => ({ id, at, author, body: `/approve ${sha}` })

export class FakeForge {
  issues: FakeIssue[] = []
  pulls: FakePull[] = []
  approvers = `# trusted\n${OWNER}\n`
  down = false
  /** Endpoints (matched as a substring) that fail while the others answer. */
  broken: string[] = []
  requests: string[] = []
  merges: string[][] = []
  /** What a push does to the PR between the last read and the merge. */
  beforeMerge = () => {}
  /** Worktree → its commit and whether it is clean. */
  trees = new Map<string, { head: string; clean: boolean }>()

  run = async (cmd: string, args: string[]): Promise<string | undefined> => {
    if (cmd === "git") return this.git(args)
    if (this.down) return undefined
    if (cmd.endsWith("/forge-merge")) return this.merge(args)
    const path = args[0] ?? ""
    this.requests.push(path)
    if (this.broken.some((b) => path.includes(b))) return undefined
    const reply = this.reply(new URL(path.replace("/repos/OffworldNexus/flocon", ""), "http://forge"))
    return reply === undefined ? undefined : JSON.stringify(reply)
  }

  private git(args: string[]): string | undefined {
    const tree = this.trees.get(args[1] ?? "")
    if (!tree) return undefined
    return args[2] === "status" ? (tree.clean ? "" : " M src/main.rs\n") : `${tree.head}\n`
  }

  private merge(args: string[]): string | undefined {
    this.merges.push(args)
    this.beforeMerge()
    const pull = this.pulls.find((p) => p.number === Number(args[0]))
    if (!pull || (pull.sha ?? SHA) !== args[1]) return undefined
    pull.merged = true
    pull.state = "closed"
    return ""
  }

  private reply(url: URL): unknown {
    const page = <T>(items: T[]) => {
      const n = Number(url.searchParams.get("page") ?? 1)
      return items.slice((n - 1) * 50, n * 50) // the server caps a page at 50 whatever `limit` says
    }
    const open = (i: FakeIssue) => (i.state ?? "open") === "open"
    const [, kind, id, part] = url.pathname.split("/")
    const number = Number(id)
    const issue = [...this.issues, ...this.pulls].find((i) => i.number === number)
    const pull = this.pulls.find((p) => p.number === number)
    if (url.pathname === "/contents/.forgejo/APPROVERS") {
      return url.searchParams.get("ref") === "develop" ? { encoding: "base64", content: Buffer.from(this.approvers).toString("base64") } : undefined
    }
    if (url.pathname === "/issues") return page(this.issues.filter(open).map((i) => this.issue(i)))
    if (url.pathname === "/pulls") return page(this.pulls.filter(open).map((p) => this.pull(p)))
    if (kind === "commits") return this.status(this.pulls.find((p) => (p.sha ?? SHA) === id))
    if (kind === "issues" && issue) {
      if (!part) return this.issue(issue)
      if (part === "comments") return (issue.comments ?? []).map((c) => this.comment(c)) // never paged
      if (part === "dependencies") return page((issue.blockedBy ?? []).map((n) => this.issue(this.issues.find((i) => i.number === n) ?? { number: n })))
    }
    if (kind === "pulls" && pull) {
      if (!part) return this.pull(pull)
      if (part === "files") return page((pull.files ?? ["src/main.rs"]).map((f) => (typeof f === "string" ? { filename: f, status: "changed" } : { filename: f.to, previous_filename: f.from, status: "renamed" })))
      if (part === "reviews") {
        return page((pull.reviews ?? []).map((r) => ({ id: r.id, user: user(r.author), state: r.state, body: r.body, submitted_at: iso(r.at), dismissed: r.dismissed ?? false, stale: r.stale ?? false, official: true })))
      }
    }
    return undefined
  }

  private comment(c: FakeComment) {
    return { id: c.id, user: user(c.author), body: c.body, created_at: iso(c.at), updated_at: iso(c.at) }
  }

  private issue(i: FakeIssue) {
    const pull = this.pulls.find((p) => p.number === i.number)
    return {
      number: i.number,
      title: i.title ?? `Issue ${i.number}`,
      user: user(i.author),
      body: i.body ?? "",
      state: i.state ?? "open",
      labels: (i.labels ?? []).map((name, id) => ({ id, name })),
      comments: i.comments?.length ?? 0,
      updated_at: iso(i.updatedAt ?? T0),
      pull_request: pull ? { merged: pull.merged ?? false, draft: pull.draft ?? false } : null,
      milestone: i.milestone ? milestone(i.milestone) : null,
    }
  }

  private pull(p: FakePull) {
    return {
      ...this.issue(p),
      draft: p.draft ?? false,
      merged: p.merged ?? false,
      mergeable: p.mergeable ?? !p.draft,
      base: { ref: p.base ?? "develop", repo_id: 7 },
      head: { ref: p.head, sha: p.sha ?? SHA, repo_id: p.fork ? 8 : 7 },
    }
  }

  private status(p: FakePull | undefined) {
    const checks = p?.checks === undefined ? ["success"] : p.checks
    const worst = ["error", "failure", "warning", "pending"].find((s) => checks?.includes(s)) ?? "success"
    return { state: checks ? worst : "", total_count: checks?.length ?? 0, statuses: checks?.map((status, id) => ({ id, status, context: `check ${id}` })) ?? null }
  }
}

/** Timers fire only when a test advances the clock. */
export class FakeTime {
  now = T0
  private timers = new Map<number, { at: number; fn: () => unknown }>()
  private next = 1

  clock = () => this.now
  timer = {
    set: (fn: () => unknown, ms: number) => {
      this.timers.set(this.next, { at: this.now + ms, fn })
      return this.next++
    },
    clear: (handle: unknown) => void this.timers.delete(handle as number),
  }

  async advance(ms: number): Promise<void> {
    const end = this.now + ms
    for (;;) {
      const due = [...this.timers].filter(([, t]) => t.at <= end).sort((a, b) => a[1].at - b[1].at)[0]
      if (!due) break
      this.timers.delete(due[0])
      this.now = Math.max(this.now, due[1].at)
      await due[1].fn()
    }
    this.now = end
  }
}

export const C1 = "ses_conductor1"
export const C2 = "ses_conductor2"
let nextPid = 1000
const livePids = new Set<number>()

export interface Harness {
  autopilot: Autopilot
  forge: FakeForge
  time: FakeTime
  prompts: { sessionID: string; text: string }[]
  switched: { sessionID: string; agent: string }[]
  /** While on, OpenCode rejects every prompt. */
  reject: { on: boolean }
  root: string
  deps: Deps
}

/** One OpenCode server on a checkout. Pass a previous harness to start another server on the same one. */
export async function harness(on: Partial<Pick<Harness, "root" | "forge" | "time">> & { serverStart?: number } = {}): Promise<Harness> {
  const root = on.root ?? mkdtempSync(join(tmpdir(), "flocon-root-"))
  const forge = on.forge ?? new FakeForge()
  const time = on.time ?? new FakeTime()
  const prompts: Harness["prompts"] = []
  const switched: Harness["switched"] = []
  const reject = { on: false }
  const pid = nextPid++
  livePids.add(pid)
  const deps: Deps = {
    root,
    stateDir: join(root, ".opencode", "state"),
    forgeApi: "/fake/forge-api",
    serverStart: on.serverStart ?? T0 - MIN,
    clock: time.clock,
    timer: time.timer,
    run: forge.run,
    pid,
    alive: (p) => livePids.has(p),
    prompt: async (sessionID, text) => {
      if (reject.on) throw new Error("prompt rejected")
      prompts.push({ sessionID, text })
    },
    switchAgent: async (sessionID, agent) => void switched.push({ sessionID, agent }),
  }
  const autopilot = new Autopilot(deps)
  await autopilot.load()
  return { autopilot, forge, time, prompts, switched, reject, root, deps }
}

/** The server dies: its autopilot stops and its process is gone. */
export function kill(h: Harness): void {
  h.autopilot.dispose()
  livePids.delete(h.deps.pid)
}

/** A harness whose /start turn just ended. */
export async function claimed(): Promise<Harness> {
  const h = await harness()
  await h.autopilot.claim(C1, "conductor")
  await h.autopilot.onEvent("session.execution.succeeded", { sessionID: C1 })
  return h
}

export async function turn(h: Harness, sessionID = C1): Promise<void> {
  await h.autopilot.onEvent("session.execution.started", { sessionID })
  await h.autopilot.onEvent("session.execution.succeeded", { sessionID })
}

export const sentKeys = (h: Harness) => h.prompts.flatMap((p) => [...p.text.matchAll(/^- \[([^\]]+)\]/gm)].map((m) => m[1] as string))

export function worktree(h: Harness, name: string, head = SHA): string {
  const path = join(h.root, ".worktrees", name)
  mkdirSync(path, { recursive: true })
  h.forge.trees.set(path, { head, clean: true })
  return path
}

let calls = 0
/** The conductor's dispatch, as OpenCode shows it to the policy. */
export function dispatch(h: Harness, agent: string, issue: number, path: string, extra: Record<string, unknown> = {}, lines = ""): Promise<string | undefined> {
  return h.autopilot.beforeTool({ tool: "subagent", agent: "conductor", sessionID: C1, callID: `call-${++calls}`, input: { agent, prompt: `ISSUE: #${issue}\nWORKTREE: ${path}\nGOAL: do it\n${lines}`, ...extra } })
}

const MODELS: Record<string, string> = { haiku: "haiku", sonnet: "sonnet" }
/** The child session of the last dispatch starts, and takes one step on the given model. */
export async function childStarts(h: Harness, sessionID: string, agent: string, model = "haiku"): Promise<void> {
  await h.autopilot.onEvent("session.created", { sessionID, parentID: C1, agent })
  await h.autopilot.onEvent("session.execution.started", { sessionID })
  await h.autopilot.onEvent("session.step.started", { sessionID, agent, model: { id: MODELS[model] ?? model, providerID: "claude-agent", variant: "high" } })
}
export const childEnds = (h: Harness, sessionID: string) => h.autopilot.onEvent("session.execution.succeeded", { sessionID })

export const passed = (sha = SHA, over: Partial<ReviewRecord> = {}): ReviewRecord => ({ sha, verdict: "PASS", issue: 12, sessionID: "ses_reviewer", at: T0, ...over })
export const recordPass = (h: Harness, sha = SHA) => saveReview(h.deps.stateDir, passed(sha))
