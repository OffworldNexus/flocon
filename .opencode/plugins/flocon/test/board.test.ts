import { describe, expect, test } from "bun:test"
import { board, describe as describeIssue, waitingOnHuman } from "../src/board.ts"
import type { Issue, Milestone, Snapshot } from "../src/forge.ts"

const OWNER = "Xowap"
const OPEN: Milestone = { id: 12, title: "A filesystem you can trust", open: true, created: 0 }
const CLOSED: Milestone = { id: 11, title: "Old goal", open: false, created: 0 }

const issue = (number: number, extra: Partial<Issue> = {}): Issue => ({
  number,
  title: `Issue ${number}`,
  author: OWNER,
  body: "",
  state: "open",
  labels: [],
  updatedAt: 0,
  isPull: false,
  commentCount: 0,
  comments: [],
  ...extra,
})

const snapshot = (issues: Issue[]): Snapshot => ({ approvers: [OWNER], issues, pulls: [] })
const lines = (text: string[]) => text.join("\n")

describe("the board shows which milestone an issue belongs to", () => {
  test("in /status and in flocon_read", () => {
    const s = snapshot([issue(30, { milestone: OPEN }), issue(31)])
    expect(lines(board(s, new Map(), 0))).toContain(`#30 [] Issue 30 · milestone "${OPEN.title}"`)
    expect(lines(board(s, new Map(), 0))).not.toContain("#31 [] Issue 31 ·")
    expect(describeIssue(issue(30, { milestone: CLOSED }), undefined, [OWNER], new Map(), 0)).toContain(`milestone "${CLOSED.title}", closed`)
  })
})

describe("the owner releases only what no open milestone holds", () => {
  test("to release leaves out the issues of open milestones, which the conductor releases", () => {
    const s = snapshot([issue(30, { milestone: OPEN }), issue(31, { milestone: CLOSED }), issue(32)])
    const section = lines(waitingOnHuman(s, new Map(), 0))
    expect(section).toContain("#31 Issue 31")
    expect(section).toContain("#32 Issue 32")
    expect(section).not.toContain("#30 Issue 30")
    expect(section).toContain("the conductor releases the issues of open milestones")
  })
})
