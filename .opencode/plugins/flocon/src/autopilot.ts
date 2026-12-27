/**
 * Keeps one conductor working on what the forge says is actionable, without a model ever waiting or polling.
 *
 *  - Lease. `/start` makes a session the conductor: the only one that is prompted and that the policy lets act. A later
 *    claim supersedes it. `lease.json` is read again before every decision, so two OpenCode servers on one checkout agree.
 *  - Events. OpenCode tells whether the conductor is busy and which subagents run (lanes.ts); a subagent's report wakes
 *    its parent natively. This adds what OpenCode cannot see: checks, verdicts, human comments, released issues, work cut
 *    by a restart, and stalls (work.ts).
 *  - Reconciliation. Code, not a model, reads the forge on a timer that backs off from 1 to 10 minutes while nothing
 *    changes, and prompts the conductor only for a new item (ledger.ts).
 *  - Holds. Nothing is sent when paused, without a lease, after the operator pressed Esc (until they write again), during
 *    a provider usage limit, or when the forge cannot be read.
 */
import { existsSync, readFileSync } from "node:fs"
import { join, relative, resolve } from "node:path"
import { board, describe, waitingOnHuman } from "./board.ts"
import { AGENT_MARKER, BASE_BRANCH, CONDUCTOR, MAX_READERS, MAX_SENDS, MAX_WRITERS, OWN_START_WINDOW_MS, POLL_MAX_MS, POLL_MIN_MS, PROMPT_TIMEOUT_MS, READERS, SETTLE_MS, WRITERS } from "./config.ts"
import { parseBrief } from "./dispatch.ts"
import { Forge, type Run, type Snapshot } from "./forge.ts"
import { forgeCommand, type Target } from "./forge-command.ts"
import { Lanes, modelName } from "./lanes.ts"
import { Ledger } from "./ledger.ts"
import { classify, type ExecutionError } from "./limits.ts"
import { type Call, check, type Facts, inputOf } from "./policy.ts"
import { describeInput } from "./redact.ts"
import { judge, readReviews, saveReview } from "./reviews.ts"
import { appendLog, readJson, writeJson } from "./store.ts"
import { isTrusted, voice } from "./trust.ts"
import { actionable, type Item, needsBlockers, stallWakeAt, type WorkInput } from "./work.ts"

export interface Timer {
  set(fn: () => unknown, ms: number): unknown
  clear(handle: unknown): void
}

export interface Deps {
  root: string
  stateDir: string
  serverStart: number
  clock: () => number
  timer: Timer
  /** Runs a command: stdout, or undefined when it failed or timed out. */
  run: Run
  /** The path of `.opencode/bin/forge-api` in the main checkout. */
  forgeApi: string
  prompt: (sessionID: string, text: string) => Promise<unknown>
  /** Agent and parent of a session the autopilot did not see created (after a restart). */
  describe?: (sessionID: string) => Promise<{ agent: string; parentID?: string } | undefined>
  /** Makes a session run as the given agent for its next turns. */
  switchAgent?: (sessionID: string, agent: string) => Promise<unknown>
  /** This server's process, and whether another process still lives. */
  pid: number
  alive: (pid: number) => boolean
}

export interface Lease {
  sessionID: string
  generation: number
  claimedAt: number
}

/** `lease.json`: shared by every server on this checkout. */
interface Shared {
  enabled: boolean
  lease?: Lease
  /** The server that prompts the conductor. Another one takes over only once this process is dead. */
  deliverer?: number
}

interface State {
  silenced: boolean
  limitedUntil?: number
  limitResetPending?: number
  lastPromptAt?: number
}

export interface SessionEvent {
  sessionID?: string
  parentID?: string
  agent?: string
  reason?: string
  error?: ExecutionError
  model?: { id: string; providerID: string; variant?: string }
}

const LIMIT_SLACK_MS = 60_000

export class Autopilot {
  readonly lanes: Lanes
  private readonly forge: Forge
  private ledger = new Ledger()
  private state: State = { silenced: false }
  private shared: Shared = { enabled: false }
  private conductorBusy = false
  private lastChildEndAt?: number
  private interrupted = new Map<number, string[]>()
  private timer?: unknown
  private pollDelay = POLL_MIN_MS
  private stallWake?: number
  /**
   * The last prompt and its items, until that turn ends. Only a turn of the same session that started after the prompt
   * acknowledges them. Not persisted: after a restart the items resend on their schedule.
   */
  private awaiting?: { sessionID: string; keys: string[]; started: boolean }
  private fingerprint?: string
  private evaluating?: Promise<void>
  private again = false
  private lastHold = ""
  private lastOutcome = "not evaluated yet"
  private disposed = false
  private writes = Promise.resolve()

  constructor(private readonly deps: Deps) {
    this.lanes = new Lanes(deps.clock)
    this.forge = new Forge(deps.run, deps.forgeApi)
  }

  // ---------- persistence ----------

  async load(): Promise<void> {
    const [state, lanes, ledger] = await Promise.all(["state.json", "lanes.json", "ledger.json"].map((f) => readJson(this.deps.stateDir, f)))
    if (typeof state === "object" && state !== null) this.state = { ...this.state, ...(state as Partial<State>) }
    await this.syncShared()
    this.ledger = new Ledger(ledger)
    if (typeof lanes === "object" && lanes !== null) {
      const saved = lanes as { serverStart?: number; children?: { sessionID: string; issue?: number; running?: boolean }[] }
      if (saved.serverStart !== this.deps.serverStart) {
        for (const c of saved.children ?? []) {
          if (c.running && typeof c.issue === "number") this.interrupted.set(c.issue, [...(this.interrupted.get(c.issue) ?? []), c.sessionID])
        }
      }
      this.lanes.restore(lanes, this.deps.serverStart)
    }
    const lease = this.shared.lease ? `conductor ${this.shared.lease.sessionID} (generation ${this.shared.lease.generation})` : "no lease"
    await this.log(`loaded: ${lease}, autopilot ${this.shared.enabled ? "on" : "off"}, ${this.interrupted.size} issue(s) interrupted by a restart`)
  }

  private async syncShared(): Promise<void> {
    const saved = await readJson(this.deps.stateDir, "lease.json")
    if (typeof saved !== "object" || saved === null) return
    const next = saved as Shared
    if (next.lease?.sessionID !== this.shared.lease?.sessionID) this.conductorBusy = false
    this.shared = { enabled: next.enabled === true, lease: next.lease, deliverer: typeof next.deliverer === "number" ? next.deliverer : undefined }
  }

  private writeShared(): Promise<void> {
    return writeJson(this.deps.stateDir, "lease.json", this.shared)
  }

  private save(): Promise<void> {
    const { stateDir, serverStart } = this.deps
    this.writes = this.writes
      .then(() => Promise.all([writeJson(stateDir, "state.json", this.state), writeJson(stateDir, "lanes.json", this.lanes.snapshot(serverStart)), writeJson(stateDir, "ledger.json", this.ledger.list())]))
      .then(() => undefined, (error) => this.log(`state write failed: ${String(error)}`))
    return this.writes
  }

  log(line: string): Promise<void> {
    return appendLog(this.deps.stateDir, this.deps.clock(), line)
  }

  /** Arms the first reconciliation shortly after the server starts. */
  start(): void {
    this.arm(SETTLE_MS, "startup")
  }

  dispose(): void {
    this.disposed = true
    this.disarm()
  }

  // ---------- policy ----------

  /** The issue or PR a call writes to or dispatches on. */
  private targetOf(call: Call): number | undefined {
    const input = inputOf(call)
    if (call.tool === "shell" && typeof input.command === "string") {
      const command = forgeCommand(input.command)
      return command?.kind === "write" ? command.target : undefined
    }
    const agent = String(input.agent ?? "")
    if (call.tool !== "subagent" || call.agent !== CONDUCTOR || !(WRITERS.has(agent) || READERS.has(agent))) return undefined
    return parseBrief(String(input.prompt ?? "")).issue
  }

  private async readTarget(number: number | undefined): Promise<Target | undefined> {
    if (number === undefined) return undefined
    const approvers = await this.forge.approvers()
    const issue = approvers && (await this.forge.issue(number, approvers))
    if (!approvers || !issue) return undefined
    const asked = voice(issue, approvers) === "agent"
    return { trusted: isTrusted(issue.author, approvers), pull: issue.isPull, labels: issue.labels, answered: asked && issue.comments.some((c) => voice(c, approvers) === "human") }
  }

  private facts(sessionID: string, target: Target | undefined): Facts {
    const { lease } = this.shared
    return {
      root: this.deps.root,
      lease: lease?.sessionID === sessionID ? "current" : lease ? "obsolete" : "unclaimed",
      writersRunning: this.lanes.writersRunning(),
      readersRunning: this.lanes.readersRunning(),
      worktreeOwners: (p) => this.lanes.worktreeOwners(p),
      worktreeExists: (p) => existsSync(p),
      sessionRunning: (s) => this.lanes.sessionRunning(s),
      boundWorktree: (s) => this.lanes.boundWorktree(s),
      fileText: (p) => {
        try {
          return readFileSync(p, "utf8")
        } catch {
          return undefined
        }
      },
      target,
    }
  }

  /** Called before every tool call. Returns the refusal, or undefined after recording an admitted dispatch. */
  async beforeTool(call: Call & { callID: string }): Promise<string | undefined> {
    await this.syncShared()
    const input = inputOf(call) as { agent?: string; prompt?: string; sessionID?: string }
    const brief = parseBrief(String(input.prompt ?? ""))
    const worktree = brief.worktree ? resolve(this.deps.root, brief.worktree) : undefined
    const target = await this.readTarget(this.targetOf(call))
    const reviewing = call.tool === "subagent" && READERS.has(input.agent ?? "") && worktree ? await this.head(worktree) : undefined
    // No await between the decision and the reservation: parallel dispatches of one message must see each other.
    const reason = check(call, this.facts(call.sessionID, target))
    if (reason) {
      await this.log(`refused ${call.agent}/${call.tool} in ${call.sessionID}: ${reason} (input: ${describeInput(call)})`)
      return reason
    }
    if (call.tool === "subagent") {
      this.lanes.reserve({ callID: call.callID, parentID: call.sessionID, agent: input.agent ?? "", issue: brief.issue, worktree, sessionID: input.sessionID || undefined, reviewing })
      if (brief.issue !== undefined) this.interrupted.delete(brief.issue)
      void this.save()
    }
    return undefined
  }

  afterTool(callID: string, tool: string, ok: boolean): void {
    if (tool !== "subagent") return
    if (ok) this.lanes.settle(callID)
    else this.lanes.cancel(callID)
    void this.save()
  }

  private async head(worktree: string): Promise<string | undefined> {
    return (await this.deps.run("git", ["-C", worktree, "rev-parse", "HEAD"]))?.trim()
  }

  // ---------- tools ----------

  async claim(sessionID: string, agent: string): Promise<string> {
    if (agent !== CONDUCTOR) return `Refused: only the ${CONDUCTOR} agent can hold the lease (this session runs ${agent}).`
    await this.syncShared()
    const previous = this.shared.lease
    const generation = previous?.sessionID === sessionID ? previous.generation : (previous?.generation ?? 0) + 1
    this.shared = { enabled: true, lease: { sessionID, generation, claimedAt: this.deps.clock() }, deliverer: this.deps.pid }
    await this.writeShared()
    // /start runs one turn as the conductor; the session must stay the conductor for the turns that follow.
    await this.deps.switchAgent?.(sessionID, CONDUCTOR).catch((error) => this.log(`switching ${sessionID} to ${CONDUCTOR} failed: ${String(error)}`))
    this.state.silenced = false
    this.conductorBusy = true // claim runs inside the conductor's turn
    this.lastOutcome = "lease claimed: first reconciliation when this turn ends"
    await this.save()
    const superseded = previous && previous.sessionID !== sessionID ? ` Session ${previous.sessionID} is now obsolete and can only read.` : ""
    await this.log(`lease: ${sessionID} holds generation ${generation}; autopilot on.${superseded}`)
    return `Lease held: generation ${generation}. Autopilot on.${superseded}`
  }

  async pause(): Promise<string> {
    await this.syncShared()
    this.shared.enabled = false
    await this.writeShared()
    this.disarm()
    await this.save()
    await this.log("autopilot paused")
    return "Autopilot off. Running subagents finish their work; nothing new is sent until /start."
  }

  /** The local state, then the board as the forge has it now. */
  async status(): Promise<string> {
    await this.syncShared()
    const now = this.deps.clock()
    const { silenced, limitedUntil } = this.state
    const { enabled, lease } = this.shared
    const lines = [
      `autopilot: ${enabled ? "on" : "off"}${silenced ? " (silenced by the operator)" : ""}${limitedUntil && limitedUntil > now ? ` (usage limit until ${new Date(limitedUntil).toISOString()})` : ""}`,
      `lease: ${lease ? `${lease.sessionID} generation ${lease.generation} since ${new Date(lease.claimedAt).toISOString()}` : "none"}; conductor ${this.conductorBusy ? "busy" : "idle"}`,
      `lanes: ${this.lanes.writersRunning()}/${MAX_WRITERS} writers, ${this.lanes.readersRunning()}/${MAX_READERS} reviewers running`,
      ...this.lanes
        .list()
        .slice(0, 8)
        .map((c) => `  ${c.running ? `RUNNING ${formatElapsed(now - c.startedAt)}` : "idle"} ${c.agent} ${c.sessionID}${c.issue !== undefined ? ` #${c.issue}` : ""}${c.worktree ? ` ${relative(this.deps.root, c.worktree)}` : ""} · model ${c.model ?? "pending"}`),
      `interrupted by a restart: ${[...this.interrupted].map(([n, ids]) => `#${n} (${ids.join(", ")})`).join(", ") || "none"}`,
      `last reconciliation: ${this.lastOutcome}; next in ${Math.round(this.pollDelay / 1000)}s at most`,
      ...this.ledger.list().map((e) => `  ${e.sends >= MAX_SENDS ? "PARKED" : `sent ${e.sends}x`} ${e.key}`),
    ]
    const [snapshot, reviews] = await Promise.all([this.forge.snapshot(needsBlockers), readReviews(this.deps.stateDir)])
    return [...lines, ...(snapshot ? board(snapshot, reviews, now) : [UNREADABLE])].join("\n")
  }

  async human(): Promise<string> {
    const [snapshot, reviews] = await Promise.all([this.forge.snapshot(needsBlockers), readReviews(this.deps.stateDir)])
    return snapshot ? waitingOnHuman(snapshot, reviews, this.deps.clock()).join("\n") : UNREADABLE
  }

  async read(number: number): Promise<string> {
    if (!Number.isInteger(number) || number < 1) return "Give the number of an issue or PR."
    const approvers = await this.forge.approvers()
    const issue = approvers && (await this.forge.issue(number, approvers))
    if (!approvers || !issue) return `#${number} cannot be read: it does not exist, or ${UNREADABLE}`
    const pull = issue.isPull ? await this.forge.pull(number, approvers) : undefined
    if (issue.isPull && !pull) return `PR #${number} cannot be read completely: ${UNREADABLE}`
    return describe(issue, pull, approvers, await readReviews(this.deps.stateDir), this.deps.clock())
  }

  /**
   * The lane comment of a session, with the model the harness saw. The conductor posts it as is: a model it wrote itself
   * would be a claim, and escalations are counted from these comments.
   */
  laneComment(sessionID: string, attempt: number): string {
    const lane = this.lanes.child(sessionID)
    if (!lane) return `No such lane: ${sessionID} is not a tracked session (see flocon_status).`
    if (!lane.model) return `Model not reported yet for ${sessionID}: it is recorded when the session's first step starts. Post the lane comment when its report arrives.`
    const worktree = lane.worktree ? ` · worktree ${relative(this.deps.root, lane.worktree)}` : ""
    return `${AGENT_MARKER}\nLane: ${lane.agent} ${lane.sessionID} · model ${lane.model}${worktree} · attempt ${attempt}`
  }

  /** The reviewer's verdict on the commit it was sent to review. */
  async recordVerdict(sessionID: string, agent: string, verdict: string): Promise<string> {
    const lane = this.lanes.child(sessionID)
    const [head, status] = lane?.worktree ? await Promise.all([this.head(lane.worktree), this.deps.run("git", ["-C", lane.worktree, "status", "--porcelain"])]) : []
    const judged = judge({ agent, sessionID, lane, verdict, head, clean: status === undefined ? undefined : status.trim() === "" })
    if ("refused" in judged) {
      await this.log(`verdict of ${sessionID} not recorded: ${judged.refused}`)
      return `Not recorded: ${judged.refused}.`
    }
    await saveReview(this.deps.stateDir, { ...judged.record, at: this.deps.clock() })
    await this.log(`verdict: ${judged.record.verdict} on ${judged.record.sha} (#${judged.record.issue}) by ${sessionID}`)
    return `Recorded: ${judged.record.verdict} on ${judged.record.sha}. A push of any other commit needs a new review.`
  }

  // ---------- events ----------

  async onEvent(type: string, data: SessionEvent): Promise<void> {
    if (this.disposed || !data.sessionID) return
    const id = data.sessionID
    const now = this.deps.clock()
    const isConductor = id === this.shared.lease?.sessionID

    if (type === "session.step.started") {
      const lane = data.model && this.lanes.modelSeen(id, modelName(data.model))
      if (!lane) return
      await this.log(`model seen: ${id} (${lane.agent}${lane.issue !== undefined ? `, #${lane.issue}` : ""}): ${lane.model}`)
      return this.save()
    }
    if (type === "session.created") {
      if (data.agent) this.lanes.created(id, data.parentID, data.agent)
      return this.save()
    }
    if (type === "session.execution.started") return isConductor ? this.conductorStarted(id, now) : this.childStarted(id)
    if (!type.startsWith("session.execution.")) return

    if (type === "session.execution.failed") {
      const c = classify(data.error, now)
      if (c.kind === "usage-limit") await this.enterLimit(c.resetAt, c.source)
    }
    if (!isConductor) {
      if (this.lanes.ended(id)) this.lastChildEndAt = now
      return this.save()
    }
    this.conductorBusy = false
    if (this.awaiting?.sessionID === id) {
      if (this.awaiting.started && type === "session.execution.succeeded") this.ledger.acknowledge(this.awaiting.keys)
      this.awaiting = undefined
    }
    if (type === "session.execution.interrupted" && data.reason === "user") {
      this.state.silenced = true
      await this.log("operator interrupted the conductor: silent until their next message")
      return this.save()
    }
    await this.save()
    this.arm(SETTLE_MS, "conductor turn ended")
  }

  private async conductorStarted(id: string, now: number): Promise<void> {
    this.conductorBusy = true
    if (this.awaiting?.sessionID === id) this.awaiting.started = true
    const recent = (t?: number) => t !== undefined && now - t < OWN_START_WINDOW_MS
    if (this.state.silenced && !recent(this.state.lastPromptAt) && !recent(this.lastChildEndAt)) {
      this.state.silenced = false
      await this.log("operator wrote to the conductor: no longer silent")
    }
    return this.save()
  }

  private async childStarted(id: string): Promise<void> {
    if (this.lanes.isTracked(id)) this.lanes.started(id)
    else {
      const info = await this.deps.describe?.(id).catch(() => undefined)
      if (info) this.lanes.started(id, info)
    }
    const issue = this.lanes.child(id)?.issue
    if (issue !== undefined) this.interrupted.delete(issue)
    return this.save()
  }

  private async enterLimit(resetAt: number, source: string): Promise<void> {
    if (this.state.limitedUntil === resetAt) return
    this.state.limitedUntil = resetAt
    this.state.limitResetPending = resetAt
    await this.log(`usage limit until ${new Date(resetAt).toISOString()} (${source}): holding every delivery`)
    await this.save()
    this.arm(resetAt - this.deps.clock() + LIMIT_SLACK_MS, "usage limit reset")
  }

  // ---------- deciding ----------

  private holdReason(): string | undefined {
    const { enabled, lease, deliverer } = this.shared
    if (!enabled) return "autopilot off"
    if (!lease) return "no conductor lease"
    if (deliverer !== undefined && deliverer !== this.deps.pid && this.deps.alive(deliverer)) return `another OpenCode server (process ${deliverer}) delivers to the conductor`
    if (this.state.silenced) return "silenced by the operator"
    if (this.state.limitedUntil !== undefined && this.deps.clock() < this.state.limitedUntil) return "usage limit"
    return undefined
  }

  private disarm(): void {
    if (this.timer !== undefined) this.deps.timer.clear(this.timer)
    this.timer = undefined
  }

  private arm(ms: number, why: string): void {
    if (this.disposed) return
    this.disarm()
    this.timer = this.deps.timer.set(() => this.evaluate(why), Math.max(0, Math.round(ms)))
  }

  /** One evaluation at a time; a trigger during one runs it again afterwards. */
  evaluate(why: string): Promise<void> {
    if (this.evaluating) {
      this.again = true
      return this.evaluating
    }
    this.evaluating = (async () => {
      do {
        this.again = false
        await this.evaluateOnce(why).catch((error) => this.log(`evaluation failed: ${String(error)}`))
      } while (this.again && !this.disposed)
    })().finally(() => {
      this.evaluating = undefined
    })
    return this.evaluating
  }

  private async evaluateOnce(why: string): Promise<void> {
    this.timer = undefined
    await this.syncShared()
    const hold = this.disposed ? "disposed" : this.holdReason()
    if (hold) {
      if (hold !== this.lastHold) await this.log(`hold (${why}): ${hold}`)
      this.lastHold = hold
      this.lastOutcome = `held: ${hold}`
      if (hold === "usage limit") this.arm((this.state.limitedUntil ?? 0) - this.deps.clock() + LIMIT_SLACK_MS, "usage limit reset")
      return
    }
    this.lastHold = ""
    this.state.limitedUntil = undefined
    if (this.shared.deliverer !== this.deps.pid) {
      this.shared.deliverer = this.deps.pid
      await this.writeShared()
      await this.log("delivering to the conductor from this server")
    }

    const [snapshot, reviews] = await Promise.all([this.forge.snapshot(needsBlockers), readReviews(this.deps.stateDir)])
    if (!snapshot) {
      this.lastOutcome = UNREADABLE
      await this.log(`${why}: ${this.lastOutcome}`)
      // A wake from an earlier decision may be in the past by now; keeping it would re-arm the timer at its minimum forever.
      this.stallWake = undefined
      return this.schedule(false)
    }
    const now = this.deps.clock()
    const work: WorkInput = {
      snapshot,
      reviews,
      writersFree: Math.max(0, MAX_WRITERS - this.lanes.writersRunning()),
      busyIssues: this.lanes.busyIssues(),
      interrupted: this.interrupted,
      activity: this.lanes.activityByIssue(),
      now,
      serverStart: this.deps.serverStart,
    }
    const items = actionable(work)
    this.stallWake = stallWakeAt(work)
    if (this.state.limitResetPending !== undefined) {
      items.push({ key: `limit-reset@${this.state.limitResetPending}`, summary: "The provider usage limit has reset. Look at every lane and resume the work that failed on it." })
    }
    const fingerprint = fingerprintOf(snapshot, items)
    const changed = fingerprint !== this.fingerprint
    this.fingerprint = fingerprint
    const due = this.ledger.due(items, now)
    this.lastOutcome = `${new Date(now).toISOString()} ${items.length} actionable, ${due.length} to send${due.length && this.conductorBusy ? " when the conductor's turn ends" : ""}`
    if (due.length && !this.conductorBusy) {
      await this.send(due)
      if (due.some((i) => i.key.startsWith("limit-reset@"))) this.state.limitResetPending = undefined
    }
    await this.save()
    this.schedule(changed || due.length > 0)
  }

  private schedule(changed: boolean): void {
    this.pollDelay = changed ? POLL_MIN_MS : Math.min(POLL_MAX_MS, this.pollDelay * 2)
    const now = this.deps.clock()
    // While the conductor is busy, the end of its turn triggers the next decision; a due resend must not spin the timer.
    const resend = this.conductorBusy ? undefined : this.ledger.nextResendIn(now)
    const stall = this.stallWake === undefined ? undefined : this.stallWake - now
    this.arm(Math.max(SETTLE_MS, Math.min(this.pollDelay, resend ?? Number.POSITIVE_INFINITY, stall ?? Number.POSITIVE_INFINITY)), "reconcile")
  }

  private async send(items: Item[]): Promise<void> {
    const { lease } = this.shared
    if (!lease) return
    await this.deps.switchAgent?.(lease.sessionID, CONDUCTOR).catch(() => undefined)
    const text = [
      `FLOCON AUTOPILOT · lease generation ${lease.generation}`,
      "New actionable state since your last turn:",
      ...items.map((i) => `- [${i.key}] ${i.summary}`),
      "",
      "Read the live state before each action, act on every item, then end your turn. Never wait inside the turn.",
    ].join("\n")
    const keys = items.map((i) => i.key)
    this.ledger.markSent(keys, this.deps.clock())
    this.awaiting = { sessionID: lease.sessionID, keys, started: false }
    this.state.lastPromptAt = this.deps.clock()
    this.conductorBusy = true
    await this.save()
    try {
      const result = await withTimeout(this.deps.prompt(lease.sessionID, text), PROMPT_TIMEOUT_MS)
      await this.log(`sent to ${lease.sessionID}${result === TIMED_OUT ? " (prompt call still running)" : ""}: ${keys.join(", ")}`)
    } catch (error) {
      this.conductorBusy = false
      this.awaiting = undefined // nothing received it: the items resend on their schedule
      await this.log(`prompt failed (will resend later): ${String(error)}`)
    }
  }
}

const UNREADABLE = `the forge, or .forgejo/APPROVERS on ${BASE_BRANCH}, cannot be read: nothing is decided`

/** `45s`, `12m`, `1h05m`: the operator compares it with how long such work normally takes. */
export function formatElapsed(ms: number): string {
  const seconds = Math.max(0, Math.floor(ms / 1000))
  if (seconds < 60) return `${seconds}s`
  const minutes = Math.floor(seconds / 60)
  return minutes < 60 ? `${minutes}m` : `${Math.floor(minutes / 60)}h${String(minutes % 60).padStart(2, "0")}m`
}

function fingerprintOf(snapshot: Snapshot, items: Item[]): string {
  return JSON.stringify([items.map((i) => i.key).sort(), snapshot.pulls.map((p) => [p.number, p.headSha, p.checks, p.mergeable, p.updatedAt]), snapshot.issues.map((i) => [i.number, i.updatedAt])])
}

const TIMED_OUT = Symbol("timed out")

/** The promise's value, or TIMED_OUT after `ms`. A slow call is not a failed one: the caller decides what it means. */
async function withTimeout<T>(promise: Promise<T>, ms: number): Promise<T | typeof TIMED_OUT> {
  let handle: ReturnType<typeof setTimeout> | undefined
  const timeout = new Promise<typeof TIMED_OUT>((done) => {
    handle = setTimeout(() => done(TIMED_OUT), ms)
  })
  promise.catch(() => {})
  try {
    return await Promise.race([promise, timeout])
  } finally {
    clearTimeout(handle)
  }
}

export const stateDirOf = (root: string) => join(root, ".opencode", "state")
