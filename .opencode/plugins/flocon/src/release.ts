/**
 * bin/release <X.Y.Z> <sha>: publish the annotated tag vX.Y.Z on origin, for one commit of develop, when everything the
 * release packages rely on holds. The owner decides each release and asks for it; the conductor runs this from the main
 * checkout, and no other agent can (policy.ts).
 *
 * Every check reads the commit itself, after a fetch: the worktree is never consulted. The commit must be on origin's
 * develop, not be its head, because develop moves on after a release is cut. Its Cargo.toml names the version, its
 * CHANGELOG.md has the dated heading for it, its checks are all green, and no tag of that name exists yet, here or on
 * origin. Then the tag is made and pushed as exactly one ref. A push that origin rejects leaves nothing behind.
 *
 * Prints one line. Exit 0 released, 1 refused, 2 usage error.
 */
import { execFile } from "node:child_process"
import { join, resolve } from "node:path"
import { promisify } from "node:util"
import { BASE_BRANCH, COMMAND_TIMEOUT_MS, REPO } from "./config.ts"
import { parseChecks, type Run } from "./forge.ts"

export interface Outcome {
  code: 0 | 1 | 2
  line: string
}

const USAGE = "usage: bin/release <X.Y.Z> <40-character sha>"
const VERSION = /^\d+\.\d+\.\d+$/
const SHA = /^[0-9a-f]{40}$/

/** The `version` of the `[package]` table of a Cargo.toml, or undefined. Other tables' versions do not count. */
export function packageVersion(toml: string): string | undefined {
  let inPackage = false
  for (const line of toml.split("\n")) {
    const header = /^\s*\[([^\]]+)\]\s*$/.exec(line)
    if (header) {
      inPackage = header[1] === "package"
      continue
    }
    const version = inPackage ? /^\s*version\s*=\s*"([^"]*)"/.exec(line) : null
    if (version) return version[1]
  }
  return undefined
}

/** Whether the changelog has the dated heading of the release: `## X.Y.Z (YYYY-MM-DD)`, as CHANGELOG.md writes it. */
export function datedHeading(changelog: string, version: string): boolean {
  return new RegExp(`^## ${version.replaceAll(".", "\\.")} \\(\\d{4}-\\d{2}-\\d{2}\\)\\s*$`, "m").test(changelog)
}

function json(text: string | undefined): unknown {
  if (text === undefined) return undefined
  try {
    return JSON.parse(text)
  } catch {
    return undefined
  }
}

/** `root` is the main checkout: git runs there, and its `.opencode/bin/forge-api` answers the checks of the commit. */
export async function release(args: string[], root: string, run: Run): Promise<Outcome> {
  const [version = "", sha = ""] = args
  if (args.length !== 2 || !VERSION.test(version) || !SHA.test(sha)) return { code: 2, line: USAGE }
  const tag = `v${version}`
  const ref = `refs/tags/${tag}`
  const refuse = (why: string): Outcome => ({ code: 1, line: `release ${tag}: refused: ${why}` })
  if (root.split("/").includes(".worktrees")) return refuse("run it from the main checkout, not from a worktree's copy")

  const git = (...words: string[]) => run("git", words)
  // The full name: a local branch or tag called origin/develop would shadow the short one.
  const origin = `refs/remotes/origin/${BASE_BRANCH}`

  // --no-tags: a fetch writes no tag, neither here nor by git's own tag following. The refspec names the remote-tracking
  // ref, so the fetch updates it whatever the checkout's configured refspec is.
  if ((await git("fetch", "--no-tags", "--quiet", "origin", `+refs/heads/${BASE_BRANCH}:${origin}`)) === undefined) return refuse(`cannot fetch origin/${BASE_BRANCH}`)
  if ((await git("cat-file", "-t", sha))?.trim() !== "commit") return refuse(`${sha} is not a commit of this checkout, after the fetch of origin/${BASE_BRANCH}`)
  if ((await git("merge-base", "--is-ancestor", sha, origin)) === undefined) return refuse(`${sha} is not on origin/${BASE_BRANCH}`)

  const checks = parseChecks(json(await run(join(root, ".opencode", "bin", "forge-api"), [`/repos/${REPO}/commits/${sha}/status?limit=50`])))
  if (checks === undefined) return refuse("cannot read the checks of the commit")
  if (checks === "none") return refuse("no check ran on the commit")
  if (checks !== "passed") return refuse(`its checks are not all green (${checks})`)

  const cargo = await git("show", `${sha}:Cargo.toml`)
  if (cargo === undefined) return refuse("the commit has no Cargo.toml")
  const found = packageVersion(cargo)
  if (found !== version) return refuse(`Cargo.toml at the commit says ${found ?? "no version"}, not ${version}`)

  const changelog = await git("show", `${sha}:CHANGELOG.md`)
  if (changelog === undefined || !datedHeading(changelog, version)) return refuse(`CHANGELOG.md at the commit has no dated heading for ${version}: \`## ${version} (YYYY-MM-DD)\``)

  const remote = await git("ls-remote", "--tags", "origin", ref)
  if (remote === undefined) return refuse("cannot read the tags of origin")
  if (remote.trim() !== "") return refuse(`${tag} already exists on origin`)
  if ((await git("rev-parse", "--verify", "--quiet", ref)) !== undefined) return refuse(`${tag} already exists in this checkout`)

  if ((await git("tag", "-a", tag, "-m", `Flocon ${version}`, sha)) === undefined) return refuse(`git could not make ${tag}`)
  // --no-follow-tags: a push.followTags setting would publish every annotated tag reachable from the commit, not only this one.
  if ((await git("push", "--quiet", "--no-follow-tags", "origin", `${ref}:${ref}`)) === undefined) {
    const there = await git("ls-remote", "--tags", "origin", ref)
    if (there === undefined) return refuse(`the push of ${tag} failed and origin cannot be read: look at origin, and keep the local tag, before doing anything else`)
    if (there.trim() !== "") return refuse(`the push reported an error, but ${tag} is on origin: look at it before doing anything else`)
    // Nothing reached origin, so the local tag is this script's own leftover: take it back, and a retry can go.
    if ((await git("tag", "-d", tag)) === undefined) return refuse(`the push of ${tag} was rejected, and its local tag could not be removed: remove it by hand (git tag -d ${tag}) before any retry`)
    return refuse(`the push of ${tag} was rejected: nothing was published, and the local tag was removed`)
  }

  // The read-back is what counts: an accepted push is not yet a tag on origin. The peeled name (`^{}`) is asked for by
  // itself: a plain pattern leaves it out, and it is the commit an annotated tag points to.
  const [peeled = "", name = ""] = ((await git("ls-remote", "origin", `${ref}^{}`)) ?? "").trim().split("\t")
  if (peeled !== sha || name !== `${ref}^{}`) return refuse(`origin does not show ${tag} on ${sha}: look at it before doing anything else`)
  return { code: 0, line: `release ${tag}: tagged ${sha.slice(0, 12)} and pushed it to origin` }
}

if (import.meta.main) {
  const exec = promisify(execFile)
  const root = resolve(import.meta.dir, "..", "..", "..", "..")
  const run: Run = async (cmd, args) => {
    try {
      return (await exec(cmd, args, { cwd: root, timeout: COMMAND_TIMEOUT_MS, maxBuffer: 16 << 20 })).stdout
    } catch {
      return undefined
    }
  }
  const outcome = await release(process.argv.slice(2), root, run)
  console.log(outcome.line)
  process.exit(outcome.code)
}
