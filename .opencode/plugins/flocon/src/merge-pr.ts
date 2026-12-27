/**
 * bin/merge-pr <pr> <head sha>: merge one PR into develop only when it is safe to do so unattended.
 *
 * The decision is verdict.ts on a fresh read, for the exact head the caller names; approvers come from develop. The forge
 * gets that head with the merge request and refuses it if the branch moved in between. The outcome is then read back:
 * an accepted request is not yet a merge.
 *
 * Prints one line. Exit 0 merged, 1 refused, 2 usage error.
 */
import { execFile } from "node:child_process"
import { join, resolve } from "node:path"
import { promisify } from "node:util"
import { BASE_BRANCH, COMMAND_TIMEOUT_MS } from "./config.ts"
import { Forge, type Run } from "./forge.ts"
import { readReviews } from "./reviews.ts"
import { verdict } from "./verdict.ts"

export interface Outcome {
  code: 0 | 1 | 2
  line: string
}

/** `root` is the main checkout: its scripts are run and its `.opencode/state/` holds the reviewer's verdicts. */
export async function mergePr(args: string[], root: string, run: Run, now: number): Promise<Outcome> {
  const [prArg = "", sha = ""] = args
  if (args.length !== 2 || !/^\d+$/.test(prArg) || !/^[0-9a-f]{40}$/.test(sha)) return { code: 2, line: "usage: bin/merge-pr <pr number> <40-character head sha>" }
  const number = Number(prArg)
  const refuse = (why: string): Outcome => ({ code: 1, line: `merge-pr #${number}: refused: ${why}` })
  if (root.split("/").includes(".worktrees")) return refuse("run it from the main checkout, not from a worktree's copy")

  const bin = join(root, ".opencode", "bin")
  const forge = new Forge(run, join(bin, "forge-api"))
  const approvers = await forge.approvers()
  if (!approvers) return refuse(`cannot read .forgejo/APPROVERS from ${BASE_BRANCH}, or it lists nobody`)
  const pull = await forge.pull(number, approvers)
  if (!pull) return refuse("cannot read the PR")
  if (pull.state !== "open") return refuse(`it is ${pull.merged ? "already merged" : pull.state}`)
  if (pull.headSha !== sha) return refuse(`its head is ${pull.headSha}, not ${sha}`)
  const v = verdict(pull, { approvers, reviews: await readReviews(join(root, ".opencode", "state")), now })
  if (v.kind !== "merge") return refuse(v.kind === "approval" ? `${v.why}, so an approver must comment /approve with this head sha` : v.why)

  await run(join(bin, "forge-merge"), [prArg, sha])
  const after = await forge.pull(number, approvers)
  if (!after) return refuse("the merge was requested but the PR cannot be read back: look at it before doing anything else")
  if (!after.merged) return refuse("the forge did not merge it (the head moved, or a branch rule refused)")
  return { code: 0, line: `merge-pr #${number}: merged ${pull.head}@${sha.slice(0, 12)} into ${BASE_BRANCH}${v.approvedBy ? ` (approved by ${v.approvedBy})` : ""}` }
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
  const outcome = await mergePr(process.argv.slice(2), root, run, Date.now())
  console.log(outcome.line)
  process.exit(outcome.code)
}
