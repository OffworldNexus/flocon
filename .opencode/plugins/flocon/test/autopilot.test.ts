import { describe, expect, test } from "bun:test"
import { readFile } from "node:fs/promises"
import { join } from "node:path"
import { agentSays, C1, C2, childEnds, childStarts, claimed, dispatch, FakeTime, type Harness, harness, kill, MIN, STRANGER, sentKeys, SHA, T0, turn, worktree } from "./fixtures.ts"

const READY = { number: 12, labels: ["kind:task", "status:ready"] }
const DAY = 24 * 60 * MIN
const EARLY = { id: 12, created: T0 - 2 * DAY }
const LATER = { id: 13, created: T0 - DAY }
const logOf = (h: Harness) => readFile(join(h.deps.stateDir, "flocon.log"), "utf8")

describe("admission", () => {
  test("released issues start in milestone order, then by number; an issue in no milestone comes last", async () => {
    const h = await claimed()
    h.forge.issues = [
      { number: 4, labels: ["kind:task", "status:ready"], milestone: LATER },
      { number: 8, labels: ["kind:task", "status:ready"], milestone: EARLY },
      { number: 3, labels: ["kind:task", "status:ready"] },
      { number: 5, labels: ["kind:task", "status:ready"], milestone: EARLY },
    ]
    await h.time.advance(MIN)
    expect(sentKeys(h)).toEqual(["ready:#5", "ready:#8", "ready:#4", "ready:#3"])
  })

  test("takes a released issue once its blockers are closed", async () => {
    const h = await claimed()
    h.forge.issues = [{ ...READY, blockedBy: [3, 4] }, { number: 3, state: "closed" }, { number: 4 }, { number: 13, labels: ["kind:task"] }, { number: 14, labels: ["status:triage"] }]
    await h.time.advance(5 * MIN)
    expect(h.prompts).toEqual([])
    h.forge.issues[2]!.state = "closed"
    await h.time.advance(10 * MIN)
    expect(sentKeys(h)).toEqual(["ready:#12"])
  })

  test("waits when the blockers cannot be read, without stopping other work", async () => {
    const h = await claimed()
    h.forge.issues = [READY, { number: 13, labels: ["status:ready"] }]
    h.forge.broken = ["/issues/12/dependencies"]
    await h.time.advance(MIN)
    expect(sentKeys(h)).toEqual(["ready:#13"])
  })

  test("skips an issue that is already started or has a PR; a released epic is planned, not implemented", async () => {
    const h = await claimed()
    h.forge.issues = [{ ...READY, labels: ["status:ready", "status:review"] }, { number: 13, labels: ["status:ready"] }, { number: 14, labels: ["kind:epic", "status:ready"] }]
    h.forge.pulls = [{ number: 40, head: "feature", body: "Fixes #13", checks: ["pending"] }]
    await h.time.advance(MIN)
    expect(sentKeys(h)).toEqual(["plan:#14"])
  })

  test("reads every page of issues", async () => {
    const h = await claimed()
    h.forge.issues = [...Array.from({ length: 120 }, (_, i) => ({ number: 100 + i })), READY]
    await h.time.advance(MIN)
    expect(sentKeys(h)).toEqual(["ready:#12"])
  })
})

describe("releases", () => {
  const released = (h: Harness) => sentKeys(h).filter((k) => k.startsWith("release:"))

  test("an issue by a stranger in the earliest open milestone is never released", async () => {
    const h = await claimed()
    h.forge.issues = [{ number: 40, author: STRANGER, milestone: EARLY }, { number: 41, milestone: LATER }]
    await h.time.advance(MIN)
    expect(released(h)).toEqual(["release:#41"])
  })

  test("the conductor releases the issues of the earliest open milestone, and only those", async () => {
    const h = await claimed()
    h.forge.issues = [
      { number: 20, milestone: LATER },
      { number: 21, labels: ["kind:task", "status:triage"], milestone: EARLY },
      { number: 22, labels: ["kind:task"], milestone: EARLY },
      { number: 23, labels: ["human"], milestone: EARLY },
      { number: 24, labels: ["status:review"], milestone: EARLY },
      { number: 25, labels: ["status:triage"] },
      { number: 26, milestone: { id: 14, created: T0 - 3 * DAY, open: false } },
    ]
    await h.time.advance(MIN)
    expect(released(h)).toEqual(["release:#21", "release:#22"])
  })

  test("the next milestone is released once the earlier one has been", async () => {
    const h = await claimed()
    h.forge.issues = [
      { number: 20, milestone: LATER },
      { number: 21, labels: ["kind:task"], milestone: EARLY },
    ]
    await h.time.advance(MIN)
    expect(released(h)).toEqual(["release:#21"])
    h.forge.issues[1]!.labels = ["kind:task", "status:ready"]
    await turn(h)
    await h.time.advance(MIN)
    expect(released(h)).toEqual(["release:#21", "release:#20"])
  })

  test("a dated milestone comes before an undated one, whatever the creation order", async () => {
    const h = await claimed()
    h.forge.issues = [
      { number: 30, milestone: EARLY },
      { number: 31, milestone: { id: 13, created: T0 - DAY, due: T0 + DAY } },
    ]
    await h.time.advance(MIN)
    expect(released(h)).toEqual(["release:#31"])
  })
})

describe("milestones", () => {
  test("the conductor sets a milestone on a trusted issue only: the forge is read for the issue", async () => {
    const h = await claimed()
    h.forge.issues = [{ number: 12 }, { number: 13, author: STRANGER }]
    const set = (command: string) => h.autopilot.beforeTool({ tool: "shell", agent: "conductor", sessionID: C1, callID: "c", input: { command } })
    expect(await set(".opencode/bin/forge-milestone 12 13")).toBeUndefined()
    expect(await set(".opencode/bin/forge-milestone 13 13")).toMatch(/outside APPROVERS/)
  })
})

describe("pull requests", () => {
  test("red checks go to the writer, unless it is already at work", async () => {
    const h = await claimed()
    h.forge.issues = [{ number: 12, labels: ["status:review"] }]
    h.forge.pulls = [{ number: 4, head: "12-x", checks: ["failure"] }]
    await dispatch(h, "implementer", 12, worktree(h, "12-x"))
    await childStarts(h, "ses_a", "implementer")
    await h.time.advance(5 * MIN)
    expect(h.prompts).toEqual([])
    await childEnds(h, "ses_a")
    await h.time.advance(10 * MIN)
    expect(sentKeys(h)).toEqual([`fix:#4@${SHA.slice(0, 12)}:checks failed`])
  })

  test("a PR that just changed is not called conflicting: the forge may still be computing", async () => {
    const h = await claimed()
    h.forge.pulls = [{ number: 4, head: "12-x", mergeable: false, updatedAt: T0 }]
    await h.time.advance(MIN)
    expect(h.prompts).toEqual([])
    await h.time.advance(5 * MIN)
    expect(sentKeys(h)).toEqual([`fix:#4@${SHA.slice(0, 12)}:not mergeable into develop`])
  })

  test("feedback wakes the conductor until an agent answers", async () => {
    const h = await claimed()
    h.forge.pulls = [{ number: 4, head: "12-x", checks: ["pending"], comments: [{ id: 7, at: T0, body: "Split this." }] }]
    await h.time.advance(MIN)
    expect(sentKeys(h)).toEqual(["feedback:#4@c7"])
    h.forge.pulls[0]!.comments!.push(agentSays(8, T0 + 1, "Done."))
    await turn(h)
    await h.time.advance(60 * MIN)
    expect(h.prompts).toHaveLength(1)
  })
})

describe("delivery", () => {
  test("nothing is sent while the conductor is busy; it is sent when the turn ends", async () => {
    const h = await claimed()
    await h.autopilot.onEvent("session.execution.started", { sessionID: C1 })
    h.forge.issues = [READY]
    await h.time.advance(5 * MIN)
    expect(h.prompts).toEqual([])
    await h.autopilot.onEvent("session.execution.succeeded", { sessionID: C1 })
    await h.time.advance(MIN)
    expect(sentKeys(h)).toEqual(["ready:#12"])
  })

  test("an item the conductor leaves untouched is resent with a growing delay, then parked", async () => {
    const h = await claimed()
    h.forge.issues = [READY]
    for (let i = 0; i < 12; i++) {
      await h.time.advance(30 * MIN)
      await turn(h)
    }
    expect(sentKeys(h)).toEqual(["ready:#12", "ready:#12", "ready:#12"])
    expect(await h.autopilot.status()).toContain("PARKED ready:#12")
  })

  test("an unreadable forge decides nothing and is polled less and less", async () => {
    const h = await claimed()
    h.forge.issues = [READY]
    h.forge.broken = ["/"]
    await h.time.advance(60 * MIN)
    expect(h.prompts).toEqual([])
    expect(h.forge.requests.length).toBeLessThanOrEqual(3 * 10) // three lists per attempt: 1, 2, 4, 8, then every 10 minutes
    h.forge.broken = []
    await h.time.advance(11 * MIN)
    expect(sentKeys(h)).toEqual(["ready:#12"])
  })

  test("one unreadable part of a pull request holds the whole decision", async () => {
    const h = await claimed()
    h.forge.issues = [READY]
    h.forge.pulls = [{ number: 4, head: "13-x" }]
    h.forge.broken = ["/status"]
    await h.time.advance(5 * MIN)
    expect(h.prompts).toEqual([])
  })

  test("the discussion of an issue is read again only when the issue changed", async () => {
    const h = await claimed()
    h.forge.issues = [{ number: 12, comments: [agentSays(1, T0, "Planned.")] }]
    await h.time.advance(60 * MIN)
    expect(h.forge.requests.filter((r) => r.includes("/comments"))).toHaveLength(1)
    h.forge.issues[0]!.comments!.push({ id: 2, at: h.time.now, body: "Use WAL." })
    h.forge.issues[0]!.updatedAt = h.time.now
    await h.time.advance(11 * MIN)
    expect(sentKeys(h)).toEqual(["answer:#12@c2"])
  })
})

describe("one conductor", () => {
  const act = (h: Harness, sessionID: string) => h.autopilot.beforeTool({ tool: "write", agent: "conductor", sessionID, callID: "w", input: { path: join(h.root, ".opencode/state/x.md"), content: "x" } })

  test("a newer claim, even from another server, makes the previous conductor obsolete", async () => {
    const a = await claimed()
    const b = await harness({ root: a.root, forge: a.forge, time: a.time })
    await b.autopilot.claim(C2, "conductor")
    await b.autopilot.onEvent("session.execution.succeeded", { sessionID: C2 })
    a.forge.issues = [READY]
    await a.time.advance(5 * MIN)
    expect(a.prompts).toEqual([])
    expect(b.prompts.map((p) => p.sessionID)).toEqual([C2])
    expect(await act(a, C1)).toContain("obsolete")
    expect(await act(b, C2)).toBeUndefined()
  })

  test("only the conductor agent can claim, and the session stays that agent", async () => {
    const h = await harness()
    expect(await h.autopilot.claim("ses_x", "build")).toContain("Refused")
    expect(await act(h, "ses_x")).toContain("/start")
    await h.autopilot.claim(C1, "conductor")
    expect(h.switched).toEqual([{ sessionID: C1, agent: "conductor" }])
  })

  test("Esc silences until the operator writes again; pause holds until the next claim", async () => {
    const h = await claimed()
    h.forge.issues = [READY]
    await h.autopilot.onEvent("session.execution.started", { sessionID: C1 })
    await h.autopilot.onEvent("session.execution.interrupted", { sessionID: C1, reason: "user" })
    await h.time.advance(30 * MIN)
    expect(h.prompts).toEqual([])
    await turn(h)
    await h.time.advance(MIN)
    expect(sentKeys(h)).toEqual(["ready:#12"])
    await h.autopilot.pause()
    await turn(h)
    await h.time.advance(120 * MIN)
    expect(h.prompts).toHaveLength(1)
  })

  test("a usage limit holds everything until its reset", async () => {
    const h = await claimed()
    h.forge.issues = [READY]
    await h.autopilot.onEvent("session.execution.started", { sessionID: C1 })
    await h.autopilot.onEvent("session.execution.failed", { sessionID: C1, error: { message: "You've hit your weekly limit · Resets at 1/5/2026, 11:00:00 AM GMT+0." } })
    await h.time.advance(119 * MIN)
    expect(h.prompts).toEqual([])
    await h.time.advance(5 * MIN)
    expect(h.prompts).toHaveLength(1)
    expect(sentKeys(h).sort()).toEqual([`limit-reset@${Date.parse("2026-01-05T11:00:00Z")}`, "ready:#12"])
  })
})

describe("lanes", () => {
  async function ready(...names: string[]) {
    const h = await claimed()
    h.forge.issues = names.map((n) => ({ number: Number(n.split("-")[0]), labels: ["status:active"] }))
    return { h, paths: names.map((n) => worktree(h, n)) as [string, string, string] }
  }

  test("parallel dispatches in one message cannot exceed two writers; a lane is free again when its writer ends or its dispatch fails", async () => {
    const { h, paths } = await ready("12-a", "13-b", "14-c")
    const results = await Promise.all([dispatch(h, "implementer", 12, paths[0]), dispatch(h, "implementer", 13, paths[1]), dispatch(h, "implementer", 14, paths[2])])
    expect(results.filter((r) => r === undefined)).toHaveLength(2)
    const left = results.findIndex((r) => r !== undefined)
    expect(results[left]).toContain("lanes are busy")
    await childStarts(h, "ses_a", "implementer")
    await childEnds(h, "ses_a")
    const again = (callID: string) => h.autopilot.beforeTool({ tool: "subagent", agent: "conductor", sessionID: C1, callID, input: { agent: "implementer", prompt: `ISSUE: #${12 + left}\nWORKTREE: ${paths[left]}` } })
    expect(await again("fails")).toBeUndefined()
    expect(await again("busy")).toContain("already has a running writer")
    h.autopilot.afterTool("fails", "subagent", false)
    expect(await again("free")).toBeUndefined()
  })

  test("one writer per worktree, and never a writer and a reviewer in the same one", async () => {
    const { h, paths } = await ready("12-a")
    await dispatch(h, "implementer", 12, paths[0])
    await childStarts(h, "ses_a", "implementer")
    expect(await dispatch(h, "expert", 12, paths[0])).toContain("already has a running writer")
    expect(await dispatch(h, "reviewer", 12, paths[0])).toContain("frozen tree")
    await childEnds(h, "ses_a")
    expect(await dispatch(h, "reviewer", 12, paths[0])).toBeUndefined()
    await childStarts(h, "ses_r", "reviewer", "sonnet")
    expect(await dispatch(h, "implementer", 12, paths[0], { sessionID: "ses_a" })).toContain("reviewer (ses_r) is reading")
  })

  test("a worktree's writer is resumed, never silently replaced", async () => {
    const { h, paths } = await ready("12-a")
    await dispatch(h, "implementer", 12, paths[0])
    await childStarts(h, "ses_a", "implementer")
    expect(await dispatch(h, "implementer", 12, paths[0], { sessionID: "ses_a" })).toContain("already running")
    await childEnds(h, "ses_a")
    expect(await dispatch(h, "implementer", 12, paths[0])).toContain("Resume it with sessionID ses_a")
    expect(await dispatch(h, "implementer", 12, paths[0], {}, "REPLACES: ses_a")).toBeUndefined()
  })

  test("a dispatch names an existing worktree under .worktrees/ and an issue that can be read", async () => {
    const { h, paths } = await ready("12-a")
    expect(await dispatch(h, "implementer", 12, join(h.root, ".worktrees", "nope"))).toContain("does not exist")
    expect(await dispatch(h, "implementer", 12, h.root)).toContain("under .worktrees/")
    h.forge.broken = ["/issues/12"]
    expect(await dispatch(h, "implementer", 12, paths[0])).toContain("cannot be read")
  })

  test("status shows how long a lane has run since its last start", async () => {
    const { h, paths } = await ready("12-a")
    await dispatch(h, "implementer", 12, paths[0])
    await childStarts(h, "ses_a", "implementer")
    await h.time.advance(12 * MIN)
    expect(await h.autopilot.status()).toContain("RUNNING 12m implementer ses_a #12 .worktrees/12-a · model claude-agent/haiku#high")
  })
})

describe("the model ladder", () => {
  const SONNET = "claude-agent/sonnet#high"
  async function afterHaiku(model = "haiku") {
    const h = await claimed()
    h.forge.issues = [{ number: 12, labels: ["status:active"] }]
    const path = worktree(h, "12-a")
    await dispatch(h, "implementer", 12, path)
    await childStarts(h, "ses_haiku", "implementer", model)
    await childEnds(h, "ses_haiku")
    await h.time.advance(MIN)
    return { h, path }
  }
  const escalate = (h: Harness, path: string, from = "ses_haiku", extra = {}) => dispatch(h, "implementer", 12, path, { model: SONNET, ...extra }, `ESCALATES: ${from}`)

  test("Haiku, then a new Sonnet session, then the expert; the superseded session is not resumed", async () => {
    const { h, path } = await afterHaiku()
    expect(await escalate(h, path)).toBeUndefined()
    await childStarts(h, "ses_sonnet", "implementer", "sonnet")
    await childEnds(h, "ses_sonnet")
    expect(await escalate(h, path, "ses_sonnet")).toContain("expert")
    expect(await dispatch(h, "implementer", 12, path, { sessionID: "ses_haiku" })).toContain("superseded by ses_sonnet")
    expect(await dispatch(h, "expert", 12, path)).toBeUndefined()
    expect(h.autopilot.laneComment("ses_sonnet", 3)).toBe(`<!-- agent -->\nLane: implementer ses_sonnet · model ${SONNET} · worktree .worktrees/12-a · attempt 3`)
  })

  test("a model is forced only for that escalation", async () => {
    const { h, path } = await afterHaiku()
    expect(await dispatch(h, "implementer", 12, path, { model: SONNET })).toContain("ESCALATES")
    expect(await escalate(h, path, "ses_haiku", { model: "claude-agent/opus#high" })).toContain("only to escalate")
    expect(await escalate(h, path, "ses_haiku", { sessionID: "ses_haiku" })).toContain("keeps its model")
    expect(await escalate(h, path, "ses_other")).toContain("must name the latest implementer session")
    expect(await dispatch(h, "reviewer", 12, path, { model: SONNET })).toContain("only to escalate")
  })

  test("an unrecognised model stops the ladder instead of guessing", async () => {
    const { h, path } = await afterHaiku("something-else")
    expect(await escalate(h, path)).toContain("not a rung")
  })

  test("no lane comment is offered before the harness saw the model", async () => {
    const { h, path } = await afterHaiku()
    await escalate(h, path)
    await h.autopilot.onEvent("session.created", { sessionID: "ses_new", parentID: C1, agent: "implementer" })
    expect(h.autopilot.laneComment("ses_new", 1)).toContain("not reported yet")
  })
})

describe("a server restart", () => {
  /** A second server on the same checkout, some minutes after the first one died. */
  async function restarted(first: Harness, after = 2 * MIN) {
    kill(first)
    const time = new FakeTime()
    time.now = first.time.now + after
    const second = await harness({ root: first.root, forge: first.forge, time, serverStart: time.now - 1000 })
    second.autopilot.start()
    return second
  }

  test("resumes the session that was at work, once, and still refuses a second writer", async () => {
    const first = await claimed()
    first.forge.issues = [{ number: 12, labels: ["status:active"] }]
    const path = worktree(first, "12-a")
    await dispatch(first, "implementer", 12, path)
    await childStarts(first, "ses_a", "implementer")
    await first.time.advance(MIN)
    const second = await restarted(first)
    await second.time.advance(MIN)
    expect(sentKeys(second)).toEqual([`resume:#12@${second.deps.serverStart}`])
    expect(second.prompts[0]).toMatchObject({ sessionID: C1, text: expect.stringContaining("ses_a") })
    expect(await dispatch(second, "implementer", 12, path)).toContain("ses_a")
    expect(await dispatch(second, "implementer", 12, path, { sessionID: "ses_a" })).toBeUndefined()
    await turn(second)
    await second.time.advance(10 * MIN)
    expect(second.prompts).toHaveLength(1)
  })

  test("does not forget a stall whose turn it cut short", async () => {
    const first = await claimed()
    first.forge.issues = [{ number: 12, labels: ["status:active"] }]
    await first.time.advance(16 * MIN)
    await first.autopilot.onEvent("session.execution.started", { sessionID: C1 })
    const second = await restarted(first)
    await second.time.advance(20 * MIN)
    expect(sentKeys(second)).toEqual([`stalled:#12@${T0}`])
  })
})

describe("a stalled issue", () => {
  const ACTIVE = { number: 12, labels: ["status:active"] }

  test("is raised when its threshold passes, once per silence", async () => {
    const h = await claimed()
    h.forge.issues = [ACTIVE]
    await h.time.advance(14 * MIN)
    expect(h.prompts).toEqual([])
    await h.time.advance(2 * MIN)
    expect(sentKeys(h)).toEqual([`stalled:#12@${T0}`])
    for (let i = 0; i < 6; i++) {
      await turn(h)
      await h.time.advance(30 * MIN)
    }
    expect(h.prompts).toHaveLength(1)
    const at = h.time.now
    h.forge.issues = [{ ...ACTIVE, updatedAt: at }]
    await h.time.advance(20 * MIN)
    expect(sentKeys(h).at(-1)).toBe(`stalled:#12@${at}`)
  })

  test("a prompt that was rejected is not a delivery", async () => {
    const h = await claimed()
    h.forge.issues = [ACTIVE]
    h.reject.on = true
    await h.time.advance(16 * MIN)
    h.reject.on = false
    await turn(h) // a turn that never got the item acknowledges nothing
    await h.time.advance(16 * MIN)
    expect(sentKeys(h)).toEqual([`stalled:#12@${T0}`])
  })

  test("is not one that waits: in review, blocked, with a PR, an epic, or with a session at work", async () => {
    const h = await claimed()
    h.forge.issues = [
      { number: 12, labels: ["status:active", "status:review"] },
      { number: 13, labels: ["status:active", "status:blocked"] },
      { number: 14, labels: ["status:active"] },
      { number: 15, labels: ["status:active", "kind:epic"] },
      { number: 16, labels: ["status:active"] },
    ]
    h.forge.pulls = [{ number: 4, head: "14-x", checks: ["pending"] }]
    await dispatch(h, "implementer", 16, worktree(h, "16-a"))
    await childStarts(h, "ses_a", "implementer")
    await h.time.advance(120 * MIN)
    expect(h.prompts).toEqual([])
    await childEnds(h, "ses_a")
    const ended = h.time.now
    await h.time.advance(16 * MIN)
    expect(sentKeys(h)).toEqual([`stalled:#16@${ended}`])
  })
})

test("a refusal can be understood from the log, which keeps no approval, secret or document", async () => {
  const h = await claimed()
  const secret = "hunter2hunter2"
  await h.autopilot.beforeTool({ tool: "shell", agent: "implementer", sessionID: "ses_i", callID: "1", input: { command: `sleep 5; run --token ${secret} ${"x".repeat(5000)}` } })
  await h.autopilot.beforeTool({ tool: "shell", agent: "implementer", sessionID: "ses_i", callID: "2", input: { command: `echo "/approve ${SHA}"` } })
  await h.autopilot.beforeTool({ tool: "write", agent: "implementer", sessionID: "ses_i", callID: "3", input: { path: "/etc/x", content: "a whole document" } })
  const refusals = (await logOf(h)).split("\n").filter((l) => l.includes("refused"))
  expect(refusals).toHaveLength(3)
  expect(refusals[0]).toContain("sleep 5; run --token <redacted>")
  expect(refusals[0]!.length).toBeLessThan(900)
  expect(refusals[2]).toContain("/etc/x")
  for (const hidden of [secret, SHA, "a whole document"]) expect(refusals.join("\n")).not.toContain(hidden)
})
