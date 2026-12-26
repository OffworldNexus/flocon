/**
 * Which subagent sessions exist, what they work on and whether they run, from OpenCode's own events.
 *
 * A dispatch is reserved when its tool call is admitted (execute.before), before OpenCode creates the child: parallel
 * subagent calls in one assistant message therefore count against the lane limit immediately. The reservation becomes
 * a session at `session.created` (same parent and agent, oldest first) and is dropped if the call fails.
 *
 * Bindings (session → issue, worktree) survive restarts; the running flag does not survive a server restart, because the
 * server's death ends its executions. A child that executes again after a restart is marked running from its event.
 */
import { resolve } from "node:path"
import { READERS, WRITERS } from "./config.ts"
import type { WorktreeOwner } from "./dispatch.ts"

export interface Child {
  sessionID: string
  parentID?: string
  agent: string
  issue?: number
  worktree?: string
  running: boolean
  boundAt: number
  /**
   * When the session last started executing (a dispatch, or an execution.started event). `boundAt` cannot answer this:
   * it is set when a dispatch is bound, and a resumed session keeps its binding across runs. The operator reads this
   * to tell a lane that is working from one that is stuck.
   */
  startedAt: number
  /** When the session last stopped running (its execution ended, failed or was interrupted). Absent until it has. */
  endedAt?: number
  /**
   * The model the harness saw this session work with (its `session.step.started` event), as `provider/model#variant`.
   * Never taken from the session's own words or from what the conductor asked for: absent until a step ran. A session
   * keeps its model, so the one recorded here is the one that did every later step too, unless a step says otherwise.
   */
  model?: string
  /** For a reviewer: the commit its worktree was at when it was dispatched. Its verdict is about that commit only. */
  reviewing?: string
}

/** The model of a harness event in the form the agent files and the policy use. */
export function modelName(model: { id: string; providerID: string; variant?: string }): string {
  return `${model.providerID}/${model.id}${model.variant ? `#${model.variant}` : ""}`
}

interface Reservation {
  callID: string
  parentID: string
  agent: string
  issue?: number
  worktree?: string
  /** Set when the call resumes an existing session. */
  sessionID?: string
  reviewing?: string
  at?: number
}

export interface LanesSnapshot {
  serverStart: number
  children: Child[]
}

const KEEP_BINDINGS = 200
/** A new-session reservation never matched by `session.created` (a lost event) stops counting after this long. */
const RESERVATION_TTL_MS = 2 * 60_000

export class Lanes {
  private readonly children = new Map<string, Child>()
  private reservations: Reservation[] = []

  constructor(private readonly clock: () => number) {}

  /** A subagent call was admitted by the policy. */
  reserve(r: Reservation): void {
    if (!WRITERS.has(r.agent) && !READERS.has(r.agent)) return
    this.reservations.push({ ...r, worktree: r.worktree ? resolve(r.worktree) : undefined, at: this.clock() })
    if (r.sessionID) this.bind(r.sessionID, r)
  }

  /** The subagent call failed or was refused after admission. */
  cancel(callID: string): void {
    const r = this.reservations.find((x) => x.callID === callID)
    this.reservations = this.reservations.filter((x) => x.callID !== callID)
    if (r?.sessionID) {
      const child = this.children.get(r.sessionID)
      if (child) {
        child.running = false
        child.endedAt = this.clock()
      }
    }
  }

  /** The subagent call completed (the child was created or resumed); its reservation is no longer needed. */
  settle(callID: string): void {
    this.reservations = this.reservations.filter((x) => x.callID !== callID || !x.sessionID)
  }

  created(sessionID: string, parentID: string | undefined, agent: string): void {
    if (!WRITERS.has(agent) && !READERS.has(agent)) return
    const index = this.reservations.findIndex((r) => !r.sessionID && r.parentID === parentID && r.agent === agent)
    const r = index >= 0 ? this.reservations.splice(index, 1)[0] : undefined
    this.bind(sessionID, { parentID, agent, issue: r?.issue, worktree: r?.worktree, reviewing: r?.reviewing })
  }

  private bind(sessionID: string, r: { parentID?: string; agent: string; issue?: number; worktree?: string; reviewing?: string }): void {
    const old = this.children.get(sessionID)
    const now = this.clock()
    this.children.set(sessionID, {
      sessionID,
      parentID: r.parentID ?? old?.parentID,
      agent: r.agent,
      issue: r.issue ?? old?.issue,
      worktree: r.worktree ?? old?.worktree,
      running: true,
      boundAt: now,
      startedAt: now,
      model: old?.model,
      reviewing: r.reviewing,
    })
    if (this.children.size > KEEP_BINDINGS) {
      const oldest = [...this.children.values()].filter((c) => !c.running).sort((a, b) => a.boundAt - b.boundAt)[0]
      if (oldest) this.children.delete(oldest.sessionID)
    }
  }

  /** Execution events. Unknown sessions are ignored unless `describe` says they are one of ours (after a restart). */
  started(sessionID: string, describe?: { parentID?: string; agent: string }): void {
    const child = this.children.get(sessionID)
    if (child) {
      child.running = true
      child.startedAt = this.clock()
      this.reservations = this.reservations.filter((r) => r.sessionID !== sessionID)
    } else if (describe && (WRITERS.has(describe.agent) || READERS.has(describe.agent))) {
      this.bind(sessionID, describe)
    }
  }

  /**
   * A step of a tracked session started with this model. Returns the lane when this changed what we know (first sighting
   * or another model), nothing otherwise. Sessions we do not track are not ours to describe.
   */
  modelSeen(sessionID: string, model: string): Child | undefined {
    const child = this.children.get(sessionID)
    if (!child || child.model === model) return undefined
    child.model = model
    return child
  }

  ended(sessionID: string): boolean {
    const child = this.children.get(sessionID)
    if (!child) return false
    child.running = false
    child.endedAt = this.clock()
    this.reservations = this.reservations.filter((r) => r.sessionID !== sessionID)
    return true
  }

  child(sessionID: string): Child | undefined {
    return this.children.get(sessionID)
  }

  isTracked(sessionID: string): boolean {
    return this.children.has(sessionID)
  }

  private expire(): void {
    const now = this.clock()
    this.reservations = this.reservations.filter((r) => r.sessionID || now - (r.at ?? now) < RESERVATION_TTL_MS)
  }

  private runningOf(kinds: ReadonlySet<string>): number {
    this.expire()
    const running = [...this.children.values()].filter((c) => c.running && kinds.has(c.agent)).length
    const pending = this.reservations.filter((r) => !r.sessionID && kinds.has(r.agent)).length
    return running + pending
  }

  writersRunning(): number {
    return this.runningOf(WRITERS)
  }

  readersRunning(): number {
    return this.runningOf(READERS)
  }

  sessionRunning(sessionID: string): boolean {
    return this.children.get(sessionID)?.running === true
  }

  boundWorktree(sessionID: string): string | undefined {
    return this.children.get(sessionID)?.worktree
  }

  /** Sessions bound to a worktree, most recent first; pending dispatches count as running owners. */
  worktreeOwners(path: string): WorktreeOwner[] {
    const target = resolve(path)
    this.expire()
    const pending = this.reservations
      .filter((r) => !r.sessionID && r.worktree === target)
      .map((r) => ({ sessionID: `(dispatch ${r.callID})`, agent: r.agent, running: true }))
    const bound = [...this.children.values()]
      .filter((c) => c.worktree === target)
      .sort((a, b) => b.boundAt - a.boundAt)
      .map((c) => ({ sessionID: c.sessionID, agent: c.agent, running: c.running, model: c.model }))
    return [...pending, ...bound]
  }

  /** Issues with a running child (writer or reader). */
  busyIssues(): Set<number> {
    const busy = new Set<number>()
    for (const c of this.children.values()) if (c.running && c.issue !== undefined) busy.add(c.issue)
    for (const r of this.reservations) if (r.issue !== undefined) busy.add(r.issue)
    return busy
  }

  /** Per issue, the last time one of its sessions started or stopped: the activity a stall is measured from. */
  activityByIssue(): Map<number, number> {
    const at = new Map<number, number>()
    for (const c of this.children.values()) {
      if (c.issue === undefined) continue
      at.set(c.issue, Math.max(at.get(c.issue) ?? 0, c.startedAt, c.endedAt ?? 0))
    }
    return at
  }

  list(): Child[] {
    return [...this.children.values()].sort((a, b) => b.boundAt - a.boundAt)
  }

  snapshot(serverStart: number): LanesSnapshot {
    return { serverStart, children: this.list() }
  }

  /** Bindings always come back; running flags only when the snapshot was taken by this same server process. */
  restore(saved: unknown, serverStart: number): void {
    if (typeof saved !== "object" || saved === null) return
    const s = saved as Partial<LanesSnapshot>
    if (!Array.isArray(s.children)) return
    const sameServer = s.serverStart === serverStart
    for (const c of s.children) {
      if (typeof c?.sessionID !== "string" || typeof c.agent !== "string") continue
      const boundAt = Number(c.boundAt) || 0
      // Snapshots written before startedAt existed fall back to the binding time.
      this.children.set(c.sessionID, { ...c, running: sameServer && c.running === true, boundAt, startedAt: Number(c.startedAt) || boundAt })
    }
  }
}
