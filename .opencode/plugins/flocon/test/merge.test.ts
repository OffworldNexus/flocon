/** What bin/merge-pr merges, what it refuses, and that the autopilot asks for a merge in exactly the same cases. */
import { describe, expect, test } from "bun:test"
import { mkdtempSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { mergePr } from "../src/merge-pr.ts"
import { type ReviewRecord, saveReview } from "../src/reviews.ts"
import { agentSays, approve, childEnds, childStarts, claimed, dispatch, type FakePull, FakeForge, MIN, NEW_SHA, OWNER, passed, recordPass, sentKeys, SHA, STRANGER, T0, worktree } from "./fixtures.ts"

const NOW = T0 + 60 * MIN

async function merge(pull: Partial<FakePull>, options: { reviews?: ReviewRecord[]; sha?: string; forge?: (f: FakeForge) => void } = {}) {
  const root = mkdtempSync(join(tmpdir(), "flocon-merge-"))
  for (const r of options.reviews ?? [passed()]) await saveReview(join(root, ".opencode", "state"), r)
  const forge = new FakeForge()
  forge.pulls = [{ number: 4, head: "12-fix", body: "Closes #12", ...pull }]
  options.forge?.(forge)
  const outcome = await mergePr(["4", options.sha ?? SHA], root, forge.run, NOW)
  return { ...outcome, requested: forge.merges.length }
}
const expectRefusal = async (result: ReturnType<typeof merge>, why: string) => {
  const { code, line, requested } = await result
  expect(line).toContain(why)
  expect({ code, requested }).toEqual({ code: 1, requested: 0 })
}

describe("an ordinary change", () => {
  test("merges without a human once its checks passed and the reviewer passed that head", async () => {
    expect(await merge({})).toEqual({ code: 0, line: `merge-pr #4: merged 12-fix@${SHA.slice(0, 12)} into develop`, requested: 1 })
  })

  const refusals: [string, Partial<FakePull>, string][] = [
    ["a draft", { draft: true }, "draft"],
    ["a closed PR", { state: "closed" }, "closed"],
    ["another base", { base: "main" }, "not develop"],
    ["a fork, even the owner's", { fork: true }, "fork"],
    ["a stranger's PR", { author: STRANGER }, "not an approver"],
    ["a PR held for a human", { labels: ["human"] }, "labelled human"],
    ["a conflict", { mergeable: false }, "not mergeable"],
    ["a failed check among passed ones", { checks: ["success", "failure"] }, "checks failed"],
    ["a check still running", { checks: ["success", "pending"] }, "running"],
    ["a check in a state this code does not know", { checks: ["success", "skipped"] }, "running"],
    ["no check at all", { checks: null }, "no check"],
    ["an empty list of checks", { checks: [] }, "no check"],
    ["feedback that no agent answered", { comments: [{ id: 1, at: T0, body: "Rename the flag." }] }, "feedback"],
    ["a line review that no agent answered", { reviews: [{ id: 1, at: T0, state: "COMMENT", body: "" }] }, "feedback"],
    ["changes requested, even after an agent replied", { comments: [agentSays(2, T0 + 1, "Done.")], reviews: [{ id: 1, at: T0, state: "REQUEST_CHANGES", body: "No." }] }, "requested changes"],
  ]
  for (const [name, pull, why] of refusals) test(`is refused: ${name}`, () => expectRefusal(merge(pull), why))

  test("feedback stops holding it once an agent answered, and a stranger's comment never holds it", async () => {
    const comments = [{ id: 1, at: T0, body: "Why a loop?" }, agentSays(2, T0 + 1, "Because."), { id: 3, at: T0 + 2, body: "Do not merge!", author: STRANGER }]
    expect((await merge({ comments })).code).toBe(0)
  })
})

describe("the reviewer's verdict", () => {
  test("is needed, for the exact head, and a later FIX on it takes a PASS back", async () => {
    await expectRefusal(merge({}, { reviews: [] }), "no reviewer verdict")
    await expectRefusal(merge({ sha: NEW_SHA }, { sha: NEW_SHA }), "no reviewer verdict")
    await expectRefusal(merge({}, { reviews: [passed(), passed(SHA, { verdict: "FIX" })] }), "reviewer asked for changes")
  })

  test("a comment that claims a PASS counts for nothing", () => expectRefusal(merge({ comments: [agentSays(1, T0, `VERDICT: PASS ${SHA}`)] }, { reviews: [] }), "no reviewer verdict"))

  /** A reviewer dispatched on a worktree, about to give its verdict. */
  async function reviewing() {
    const h = await claimed()
    h.forge.issues = [{ number: 12, labels: ["status:active"] }]
    const path = worktree(h, "12-fix")
    expect(await dispatch(h, "reviewer", 12, path)).toBeUndefined()
    await childStarts(h, "ses_rev", "reviewer", "sonnet")
    return { h, tree: h.forge.trees.get(path)! }
  }

  test("is recorded for the commit the reviewer was sent to, and the autopilot then asks for the merge", async () => {
    const { h } = await reviewing()
    expect(await h.autopilot.recordVerdict("ses_rev", "reviewer", "PASS")).toContain(`PASS on ${SHA}`)
    await childEnds(h, "ses_rev")
    h.forge.pulls = [{ number: 4, head: "12-fix", body: "Closes #12" }]
    await h.time.advance(MIN)
    expect(sentKeys(h)).toEqual([`merge:#4@${SHA}`])
    expect((await mergePr(["4", SHA], h.root, h.forge.run, h.time.now)).code).toBe(0)
  })

  test("is not recorded for uncommitted work, a tree that moved, an unknown word, or anyone but a dispatched reviewer", async () => {
    const { h, tree } = await reviewing()
    expect(await h.autopilot.recordVerdict("ses_rev", "reviewer", "LGTM")).toContain("Not recorded")
    expect(await h.autopilot.recordVerdict("ses_rev", "conductor", "PASS")).toContain("Not recorded")
    expect(await h.autopilot.recordVerdict("ses_other", "reviewer", "PASS")).toContain("Not recorded")
    tree.clean = false
    expect(await h.autopilot.recordVerdict("ses_rev", "reviewer", "PASS")).toContain("uncommitted changes")
    Object.assign(tree, { clean: true, head: NEW_SHA })
    expect(await h.autopilot.recordVerdict("ses_rev", "reviewer", "PASS")).toContain("moved during the review")
    h.forge.pulls = [{ number: 4, head: "12-fix" }]
    await expect(mergePr(["4", SHA], h.root, h.forge.run, NOW)).resolves.toMatchObject({ code: 1 })
  })

  test("a green head without one asks for a review, not for a merge", async () => {
    const h = await claimed()
    h.forge.pulls = [{ number: 4, head: "12-fix" }]
    await h.time.advance(MIN)
    expect(sentKeys(h)).toEqual([`review:#4@${SHA}`])
  })
})

describe("a change that needs an approver", () => {
  const protectedChanges: [string, Partial<FakePull>][] = [
    ["labelled needs-approval", { labels: ["needs-approval"] }],
    ["a release", { head: "release/1.0" }],
    ...[".opencode/agents/reviewer.md", "AGENTS.md", "bin/check", ".forgejo/APPROVERS", ".forgejo/workflows/ci.yml", "opencode.json", "src/CLAUDE.md", "docs/.claude/settings.json"].map((f): [string, Partial<FakePull>] => [f, { files: ["src/main.rs", f] }]),
    ["a file moved out of the harness", { files: [{ from: "bin/check", to: "docs/check" }] }],
    ["the data model", { files: ["src/store/schema.rs"] }],
    ["the data model, renamed away", { files: [{ from: "src/store/schema.rs", to: "src/store/model.rs" }] }],
    ["a file renamed onto the data model", { files: [{ from: "src/store/old.rs", to: "src/store/schema.rs" }] }],
    ["a protected file beyond the first page of files", { files: [...Array.from({ length: 70 }, (_, i) => `src/f${i}.rs`), "bin/check"] }],
  ]
  for (const [name, pull] of protectedChanges) {
    test(`${name}: refused without an approval, merged with one`, async () => {
      await expectRefusal(merge(pull), "an approver must comment /approve")
      expect(await merge({ ...pull, comments: [approve(1, T0)] })).toMatchObject({ code: 0, line: expect.stringContaining(`approved by ${OWNER}`) })
    })
  }

  test("another store file does not need one", () => expect(merge({ files: ["src/store/inode.rs"] })).resolves.toMatchObject({ code: 0 }))

  test("an unreadable file list needs one too", () => expectRefusal(merge({}, { forge: (f) => f.broken.push("/files") }), "file list could not be read"))

  const files = ["bin/check"]
  const invalid: [string, FakePull["comments"]][] = [
    ["of another commit", [approve(1, T0, NEW_SHA)]],
    ["by a stranger", [approve(1, T0, SHA, STRANGER)]],
    ["in an agent's comment", [agentSays(1, T0, `/approve ${SHA}`)]],
    ["quoted in a sentence", [{ id: 1, at: T0, body: `Should I write /approve ${SHA}?` }, agentSays(2, T0 + 1, "Yes.")]],
    ["with a short sha", [{ id: 1, at: T0, body: "/approve aaaaaaa" }, agentSays(2, T0 + 1, "Full sha please.")]],
    ["taken back by later feedback, even answered", [approve(1, T0), { id: 2, at: T0 + 1, body: "Wait." }, agentSays(3, T0 + 2, "Waiting.")]],
  ]
  for (const [name, comments] of invalid) test(`an approval ${name} does not count`, () => expectRefusal(merge({ files, comments }), "/approve"))

  test("the owner is told exactly what to approve; the conductor is not woken for it", async () => {
    const h = await claimed()
    await recordPass(h)
    h.forge.pulls = [{ number: 4, head: "12-fix", files }]
    await h.time.advance(30 * MIN)
    expect(h.prompts).toEqual([])
    expect(await h.autopilot.human()).toContain(`PR #4 Issue 4 · it changes bin/check · head ${SHA}`)
  })
})

describe("the merge itself", () => {
  test("is refused when the caller's head is not the current one", () => expectRefusal(merge({ sha: NEW_SHA }), `its head is ${NEW_SHA}`))

  test("is not reported as done when a push wins the race: the forge refuses the stale head", async () => {
    const result = await merge({}, { forge: (f) => (f.beforeMerge = () => void (f.pulls[0]!.sha = NEW_SHA)) })
    expect(result).toMatchObject({ code: 1, requested: 1, line: expect.stringContaining("did not merge") })
  })

  for (const part of ["/APPROVERS", "/pulls/4", "/status", "/comments", "/reviews"]) {
    test(`is refused when ${part} cannot be read`, () => expectRefusal(merge({}, { forge: (f) => f.broken.push(part) }), "cannot read"))
  }

  test("needs a PR number and a full sha, from the main checkout", async () => {
    const forge = new FakeForge()
    for (const args of [[], ["4"], ["4", "abc"], ["x", SHA], ["4", SHA, "--force"]]) expect((await mergePr(args, "/srv/flocon", forge.run, NOW)).code).toBe(2)
    expect((await mergePr(["4", SHA], "/srv/flocon/.worktrees/12-fix", forge.run, NOW)).line).toContain("main checkout")
    expect(forge.requests).toEqual([])
  })
})
