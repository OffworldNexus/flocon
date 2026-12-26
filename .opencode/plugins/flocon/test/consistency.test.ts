import { describe, expect, test } from "bun:test"
import { cpSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join, resolve } from "node:path"
import { findLeaks, parsePatterns } from "../src/leaks.ts"
import { lint } from "../src/lint.ts"

const REPO = resolve(import.meta.dir, "..", "..", "..", "..")

test("drift between the prompts and the code that enforces them is reported", () => {
  const dir = mkdtempSync(join(tmpdir(), "flocon-lint-"))
  for (const p of [".opencode/agents", ".opencode/commands", ".opencode/skills", ".opencode/labels.tsv", ".forgejo", "docs", "AGENTS.md"]) cpSync(join(REPO, p), join(dir, p), { recursive: true })
  expect(lint(dir)).toEqual([])
  const edit = (path: string, from: string | RegExp, to: string) => writeFileSync(join(dir, path), readFileSync(join(dir, path), "utf8").replace(from, to))
  rmSync(join(dir, ".opencode/agents/expert.md"))
  edit(".opencode/agents/implementer.md", "claude-agent/haiku#high", "claude-agent/opus#high")
  edit(".opencode/commands/start.md", "agent: conductor", "agent: lead")
  edit(".opencode/labels.tsv", /^human\t.*\n/m, "")
  writeFileSync(join(dir, ".forgejo/APPROVERS"), "# nobody\n")
  const problems = lint(dir).join("\n")
  for (const expected of ["agents/expert.md is missing", "implementer.md: runs claude-agent/opus#high", "agent lead does not exist", "human is used by the code", "lists nobody"]) expect(problems).toContain(expected)
})

describe("leaks", () => {
  // Built at run time, so that this file does not contain what it looks for.
  const path = (user: string) => ["", "home", user, "x"].join("/")

  test("a machine path or a private name is reported with its line, and the name is not repeated", () => {
    const names = parsePatterns("# comment\n\nacme-?corp\n")
    const files = [{ path: "a.md", text: `fine\nsee ${path("bob")}\nfor ACMECorp` }, { path: "docs/acme-corp.md", text: "" }, { path: "ok.md", text: "`~/x`, /homepage and /home/<user>" }]
    expect(findLeaks(files, names)).toEqual(["a.md:2: machine path", "a.md:3: private name", "docs/acme-corp.md: private name in the path"])
  })
})
