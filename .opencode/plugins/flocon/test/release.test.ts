/**
 * What bin/release tags, what it refuses, and that it moves no other ref. Real git, against a local bare repository as
 * origin; the forge is the only fake, at its process boundary (forge-api answers the commit's checks).
 */
import { describe, expect, test } from "bun:test"
import { execFile } from "node:child_process"
import { chmodSync, mkdtempSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { promisify } from "node:util"
import type { Run } from "../src/forge.ts"
import { release } from "../src/release.ts"

const exec = promisify(execFile)
const IDENTITY = { GIT_AUTHOR_NAME: "Flocon", GIT_AUTHOR_EMAIL: "flocon@example.invalid", GIT_COMMITTER_NAME: "Flocon", GIT_COMMITTER_EMAIL: "flocon@example.invalid" }

async function git(cwd: string, ...args: string[]): Promise<string> {
  return (await exec("git", args, { cwd, env: { ...process.env, ...IDENTITY } })).stdout.trim()
}

const CARGO = (version: string) => `[package]\nname = "flocon"\nversion = "${version}"\nedition = "2021"\n`
const CHANGELOG = (version: string, heading = `## ${version} (2026-12-28)`) => `# Changelog\n\n${heading}\n\nThe first packaged version.\n`
const FIRST = { "Cargo.toml": CARGO("0.2.0"), "CHANGELOG.md": CHANGELOG("0.2.0") }
const ALL_GREEN = { state: "success", total_count: 2, statuses: [{ status: "success" }, { status: "success" }] }
const REF = "refs/tags/v0.2.0"

interface Fixture {
  base: string
  origin: string
  seed: string
  root: string
  sha: string
}

/** A bare origin with develop, and the main checkout as a clone of it. `seed` is a second clone that writes history. */
async function fixture(files: Record<string, string> = FIRST): Promise<Fixture> {
  const base = mkdtempSync(join(tmpdir(), "flocon-release-"))
  const origin = join(base, "origin.git")
  const seed = join(base, "seed")
  const root = join(base, "checkout")
  await git(base, "init", "-q", "--bare", "-b", "develop", origin)
  await git(base, "init", "-q", "-b", "develop", seed)
  await git(seed, "remote", "add", "origin", origin)
  for (const [path, text] of Object.entries(files)) writeFileSync(join(seed, path), text)
  await git(seed, "add", "-A")
  await git(seed, "commit", "-qm", "Release 0.2.0")
  await git(seed, "push", "-q", "origin", "develop")
  await git(base, "clone", "-q", origin, root)
  return { base, origin, seed, root, sha: await git(seed, "rev-parse", "HEAD") }
}

/** Commits files on a branch of the seed, pushes the branch, and returns the commit. */
async function commitOn(f: Fixture, branch: string, files: Record<string, string>): Promise<string> {
  await git(f.seed, "checkout", "-q", branch)
  for (const [path, text] of Object.entries(files)) writeFileSync(join(f.seed, path), text)
  await git(f.seed, "add", "-A")
  await git(f.seed, "commit", "-qm", `Change on ${branch}`)
  await git(f.seed, "push", "-q", "origin", branch)
  return git(f.seed, "rev-parse", "HEAD")
}

/** The refs of origin, and what each one points to: a release must add its tag and nothing else. */
const refsOf = async (origin: string) => git(origin, "for-each-ref", "--format=%(refname) %(objectname)")

interface Forge {
  /** The reply to the checks of a commit; undefined is an unreadable forge. */
  status?: unknown
}

/** Runs git for real in the checkout, and answers forge-api from `forge`. Records every call. */
function runFor(f: Fixture, forge: Forge = { status: ALL_GREEN }) {
  const calls: string[][] = []
  const run: Run = async (cmd, args) => {
    calls.push([cmd, ...args])
    if (cmd.endsWith("forge-api")) return forge.status === undefined ? undefined : JSON.stringify(forge.status)
    try {
      return (await exec(cmd, args, { cwd: f.root, env: { ...process.env, ...IDENTITY }, maxBuffer: 16 << 20 })).stdout
    } catch {
      return undefined
    }
  }
  return { run, calls }
}

describe("a release", () => {
  test("is an annotated tag on the commit, pushed to origin, and the only ref that changes there", async () => {
    const f = await fixture()
    const before = await refsOf(f.origin)
    const { run } = runFor(f)
    expect(await release(["0.2.0", f.sha], f.root, run)).toEqual({ code: 0, line: `release v0.2.0: tagged ${f.sha.slice(0, 12)} and pushed it to origin` })

    expect((await refsOf(f.origin)).split("\n").sort()).toEqual([...before.split("\n"), `${REF} ${await git(f.origin, "rev-parse", REF)}`].sort())
    expect(await git(f.origin, "cat-file", "-t", REF)).toBe("tag")
    expect(await git(f.origin, "rev-parse", `${REF}^{commit}`)).toBe(f.sha)
    expect(await git(f.root, "rev-parse", `${REF}^{commit}`)).toBe(f.sha)
  })

  test("is made for a commit that develop has passed, though develop moved on since", async () => {
    const f = await fixture()
    const later = await commitOn(f, "develop", { "src.txt": "later\n" })
    const { run } = runFor(f)
    expect((await release(["0.2.0", f.sha], f.root, run)).code).toBe(0)
    expect(await git(f.origin, "rev-parse", `${REF}^{commit}`)).toBe(f.sha)
    expect(await git(f.origin, "rev-parse", "refs/heads/develop")).toBe(later)
  })

  test("a second release of the same version is refused", async () => {
    const f = await fixture()
    expect((await release(["0.2.0", f.sha], f.root, runFor(f).run)).code).toBe(0)
    const again = await release(["0.2.0", f.sha], f.root, runFor(f).run)
    expect(again).toMatchObject({ code: 1, line: expect.stringContaining("already exists on origin") })
  })
})

describe("a release is refused, and tags nothing, when", () => {
  /** Refused with `why`, and origin's refs are exactly as they were. */
  async function refused(f: Fixture, sha: string, why: string, forge?: Forge, version = "0.2.0") {
    const before = await refsOf(f.origin)
    const localBefore = await git(f.root, "tag", "--list")
    const outcome = await release([version, sha], f.root, runFor(f, forge).run)
    expect(outcome).toEqual({ code: 1, line: expect.stringContaining(why) })
    expect(await refsOf(f.origin)).toBe(before)
    expect(await git(f.root, "tag", "--list")).toBe(localBefore)
  }

  test("the commit is not on origin/develop", async () => {
    const f = await fixture()
    await git(f.seed, "checkout", "-q", "-b", "side", "develop")
    const side = await commitOn(f, "side", { "side.txt": "not merged\n" })
    await git(f.seed, "checkout", "-q", "develop")
    await git(f.root, "fetch", "-q", "origin") // the commit is in the checkout, but not on develop
    await refused(f, side, "is not on origin/develop")
  })

  test("the sha is not a commit of this checkout at all", async () => {
    const f = await fixture()
    await refused(f, "f".repeat(40), "is not a commit")
  })

  test("the sha is a tree, not a commit: refused before anything else reads it", async () => {
    const f = await fixture()
    await refused(f, await git(f.seed, "rev-parse", "HEAD^{tree}"), "is not a commit")
  })

  /** A commit on a branch of origin that is not on develop, fetched into the checkout, which then shadows develop with `name`. */
  async function shadowWithSideCommit(f: Fixture, name: "branch" | "tag"): Promise<string> {
    await git(f.seed, "checkout", "-q", "-b", "side", "develop")
    const side = await commitOn(f, "side", { "side.txt": "not merged\n" })
    await git(f.seed, "checkout", "-q", "develop")
    await git(f.root, "fetch", "-q", "origin")
    if (name === "branch") await git(f.root, "branch", "origin/develop", side)
    else await git(f.root, "tag", "origin/develop", side)
    return side
  }

  test("a local branch named origin/develop does not make a commit look like develop's", async () => {
    const f = await fixture()
    const side = await shadowWithSideCommit(f, "branch")
    await refused(f, side, "is not on origin/develop")
  })

  test("a local tag named origin/develop does not either", async () => {
    const f = await fixture()
    const side = await shadowWithSideCommit(f, "tag")
    await refused(f, side, "is not on origin/develop")
  })

  test("a shadowing local name does not refuse a commit that is on origin's develop", async () => {
    const f = await fixture()
    await shadowWithSideCommit(f, "branch")
    expect((await release(["0.2.0", f.sha], f.root, runFor(f).run)).code).toBe(0)
  })

  test("a stray annotated tag is not published with the release, even with push.followTags set", async () => {
    const f = await fixture()
    await git(f.root, "config", "push.followTags", "true")
    await git(f.root, "tag", "-a", "stray", "-m", "not a release", f.sha)
    const before = await refsOf(f.origin)
    expect((await release(["0.2.0", f.sha], f.root, runFor(f).run)).code).toBe(0)
    const added = (await refsOf(f.origin)).split("\n").filter((line) => !before.split("\n").includes(line))
    expect(added).toEqual([`${REF} ${await git(f.origin, "rev-parse", REF)}`])
    expect(await git(f.origin, "tag", "--list")).toBe("v0.2.0")
  })

  test("when origin rejects the tag and the local tag cannot be removed, the line says so", async () => {
    const f = await fixture()
    const hook = join(f.origin, "hooks", "pre-receive")
    writeFileSync(hook, '#!/bin/sh\nwhile read old new ref; do case "$ref" in refs/tags/*) echo "no tags here" >&2; exit 1;; esac; done\nexit 0\n')
    chmodSync(hook, 0o755)
    const { run } = runFor(f)
    // The process boundary: git's `tag -d` fails, as it would on a locked ref.
    const stuck: typeof run = async (cmd, args) => (args[0] === "tag" && args[1] === "-d" ? undefined : run(cmd, args))
    const outcome = await release(["0.2.0", f.sha], f.root, stuck)
    expect(outcome).toEqual({ code: 1, line: expect.stringContaining("could not be removed") })
    expect(outcome.line).toContain("by hand")
    expect(await git(f.root, "tag", "--list")).toBe("v0.2.0")
    expect(await git(f.origin, "tag", "--list")).toBe("")
  })

  test("Cargo.toml at the commit names another version", async () => {
    const f = await fixture()
    const sha = await commitOn(f, "develop", { "Cargo.toml": CARGO("0.3.0") })
    await refused(f, sha, "Cargo.toml at the commit says 0.3.0, not 0.2.0")
  })

  test("Cargo.toml at the commit has no version of its own", async () => {
    const f = await fixture()
    const sha = await commitOn(f, "develop", { "Cargo.toml": `[workspace.package]\nversion = "0.2.0"\n` })
    await refused(f, sha, "says no version")
  })

  for (const [name, changelog] of [
    ["the heading has no date", CHANGELOG("0.2.0", "## 0.2.0")],
    ["the heading is for another version", CHANGELOG("0.2.1")],
    ["the heading is not a heading", CHANGELOG("0.2.0", "0.2.0 (2026-12-28)")],
  ] as const) {
    test(`CHANGELOG.md at the commit has no dated heading for it: ${name}`, async () => {
      const f = await fixture()
      const sha = await commitOn(f, "develop", { "CHANGELOG.md": changelog })
      await refused(f, sha, "CHANGELOG.md at the commit has no dated heading for 0.2.0")
    })
  }

  test("CHANGELOG.md is missing at the commit", async () => {
    const f = await fixture()
    await git(f.seed, "rm", "-q", "CHANGELOG.md")
    await git(f.seed, "commit", "-qm", "Drop the changelog")
    await git(f.seed, "push", "-q", "origin", "develop")
    await refused(f, await git(f.seed, "rev-parse", "HEAD"), "CHANGELOG.md at the commit has no dated heading")
  })

  test("the commit has no check at all", async () => {
    const f = await fixture()
    await refused(f, f.sha, "no check ran", { status: { state: "pending", total_count: 0, statuses: null } })
  })

  for (const [name, status] of [
    ["a check failed", { state: "failure", total_count: 2, statuses: [{ status: "success" }, { status: "failure" }] }],
    ["a check is still running", { state: "pending", total_count: 2, statuses: [{ status: "success" }, { status: "pending" }] }],
    ["a check is in a state this code does not know", { state: "success", total_count: 1, statuses: [{ status: "skipped" }] }],
  ] as const) {
    test(`it is not green: ${name}`, async () => {
      const f = await fixture()
      await refused(f, f.sha, "not all green", { status })
    })
  }

  test("the forge cannot tell its checks", async () => {
    const f = await fixture()
    await refused(f, f.sha, "cannot read the checks", { status: undefined })
  })

  test("origin already has the tag", async () => {
    const f = await fixture()
    await git(f.seed, "tag", "-a", "v0.2.0", "-m", "earlier", f.sha)
    await git(f.seed, "push", "-q", "origin", "v0.2.0")
    await refused(f, f.sha, "already exists on origin")
  })

  test("only this checkout has the tag", async () => {
    const f = await fixture()
    await git(f.root, "tag", "-a", "v0.2.0", "-m", "local", f.sha)
    await refused(f, f.sha, "already exists in this checkout")
  })

  test("origin rejects the tag: nothing is published, and the local tag is taken back so that a retry can go", async () => {
    const f = await fixture()
    const hook = join(f.origin, "hooks", "pre-receive")
    writeFileSync(hook, '#!/bin/sh\nwhile read old new ref; do case "$ref" in refs/tags/*) echo "no tags here" >&2; exit 1;; esac; done\nexit 0\n')
    chmodSync(hook, 0o755)
    const before = await refsOf(f.origin)
    const outcome = await release(["0.2.0", f.sha], f.root, runFor(f).run)
    expect(outcome).toEqual({ code: 1, line: expect.stringContaining("was rejected") })
    expect(await refsOf(f.origin)).toBe(before)
    expect(await git(f.root, "tag", "--list", "v*")).toBe("")
  })
})

describe("the arguments and the place", () => {
  test("take exactly a version X.Y.Z and a 40-character sha, before any command runs", async () => {
    const f = await fixture()
    for (const args of [["0.2", f.sha], ["v0.2.0", f.sha], ["0.2.0", f.sha.slice(0, 7)], ["0.2.0", f.sha.toUpperCase()], ["0.2.0"], ["0.2.0", f.sha, "--force"], []]) {
      const { run, calls } = runFor(f)
      expect(await release(args, f.root, run)).toMatchObject({ code: 2, line: expect.stringContaining("usage") })
      expect(calls).toEqual([])
    }
  })

  test("runs only from the main checkout, never a worktree's copy, and before any command runs", async () => {
    const f = await fixture()
    const { run, calls } = runFor(f)
    expect(await release(["0.2.0", f.sha], "/srv/flocon/.worktrees/102-release-command", run)).toMatchObject({ code: 1, line: expect.stringContaining("main checkout") })
    expect(calls).toEqual([])
  })
})
