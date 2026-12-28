/**
 * What an agent may do, decided before every tool call; index.ts throws the reason back to the model.
 *
 * It guards against mistakes, drift and planted instructions. It is not a sandbox: the shell runs with the owner's
 * account, and a determined program can get around text rules (docs/development/harness.md).
 *
 *  1. Nobody waits inside a model turn: events wake the conductor.
 *  2. Nobody writes an approval, and nobody merges except through bin/merge-pr. Nobody makes or pushes a tag except
 *     through bin/release, for the conductor alone (universalGit, universalSegment).
 *  3. Nobody reads credentials, rewrites history, pushes a protected branch or discards work.
 *  4. Nobody puts a stranger's text in front of a model (forge-command.ts).
 *  5. The machine is shared: other projects' containers are left alone, heavy work goes through bin/heavy.
 *  6. Roles: the conductor owns git history, the forge and dispatch; writers edit their own worktree; reviewers read.
 *  7. Only the conductor that holds the lease acts.
 */
import { basename, resolve } from "node:path"
import { BASE_BRANCH, CONDUCTOR, FORGE_HOST, PROTECTED_BRANCHES, READERS, WRITERS } from "./config.ts"
import { dispatch, inside, type WorktreeOwner } from "./dispatch.ts"
import { githubRead, mentionsGh } from "./github.ts"
import { type ForgeCommand, forgeCommand, judgeWrite, type Target } from "./forge-command.ts"
import { type Git, isReadOnly, isShellC, outsideHeavy, parseGit, segments, UNRESOLVED, waits } from "./shell.ts"

export interface Call {
  tool: string
  agent: string
  sessionID: string
  input: unknown
}

export type LeaseStatus = "current" | "obsolete" | "unclaimed"

/** What the policy needs to know about the world, gathered by the caller. */
export interface Facts {
  /** The main checkout, never a worktree. */
  root: string
  /** Of the calling session; it matters when that session is a conductor. */
  lease: LeaseStatus
  writersRunning: number
  readersRunning: number
  /** Sessions bound to a worktree, most recent first. */
  worktreeOwners(path: string): WorktreeOwner[]
  worktreeExists(path: string): boolean
  sessionRunning(sessionID: string): boolean
  boundWorktree(sessionID: string): string | undefined
  fileText(path: string): string | undefined
  /** The issue or PR that the call is about, if any; undefined when there is none or the forge could not be read. */
  target: Target | undefined
}

type Reason = string | undefined
type Input = Record<string, unknown>

export const inputOf = (call: Call): Input => (typeof call.input === "object" && call.input !== null ? (call.input as Input) : {})
const commandOf = (call: Call): string | undefined => {
  const command = inputOf(call).command
  return call.tool === "shell" && typeof command === "string" ? command : undefined
}

const WAIT = "No waiting inside a model turn: no sleep, watch, wait or polling loop. End your turn. The autopilot wakes the conductor when a check, an approval, a verdict or a comment changes, and a subagent's report wakes its parent."
const CREDENTIAL = "Do not read, print or pass credentials."
/** Tokens, keys and environment files: fj's store, OpenCode's login and server files, ssh, netrc, `.env`. */
const CREDENTIALS =
  /forgejo-cli|\bkeys\.json\b|\.local\/share\/?[^\s'"/]*[*?[]|\.ssh(\/|\b)|\.netrc\b|\.credentials|\.config\/gh(\/|\b)|opencode\/(auth|service)|\bservice(-[\w.-]+)?\.json\b|[A-Z]+_(TOKEN|API_KEY)\b|\/proc\/\S*environ|(^|[\s/'"=<])\.env(?!\.example)(\.[\w.-]+)?(?=$|[\s'";|&)])/
/** A recursive search from the home directory or above passes through all of them. */
const HOME_ROOT = /^(~|\$HOME|\$\{HOME\})(\/\.(config|local)(\/share)?)?\/?$|^\/(home|root)?(\/[^/]+)?(\/\.(config|local)(\/share)?)?\/?$/
const isHomeRoot = (path: string) => path === "/" || (/^(~|\$|\/home|\/root)/.test(path) && HOME_ROOT.test(path))
const HOME_SEARCH = "Do not search the home directory: credentials live there. Search the repository."
/** Written by the plugin only: they hold the lease, the lanes and the reviewer's verdicts. */
const STATE_FILE = /(^|\/)(lease|lanes|ledger|state|reviews)\.json\b/
const STATE = "The harness's own state is written by the plugin only."
const APPROVAL_TOKEN = /\/approve\s+[0-9a-f]{7,64}\b/i
/** The one form of the release call: a version and a full commit, nothing else. */
const RELEASE = /^(\.\/)?bin\/release \d+\.\d+\.\d+ [0-9a-f]{40}$/
/** The release script by its path, wherever it is named: run by `bun`, `bin/heavy`, `source`, `.`, `exec`… */
const RELEASE_PATH = /(^|[\s/'"])(bin\/release|release\.ts)(?=$|[\s'";|&)])/
const RELEASE_RUN = "bin/release runs only as `bin/release <X.Y.Z> <40-character sha>` by the conductor, alone on its line: never through bun, bin/heavy, source or a path. Its tests run with `bun test test/release.test.ts`."
const TAG_REF = "Tags are made by bin/release only: never write a ref under refs/tags, or packed-refs, by hand."
/** A ref named by a shorthand (`tags/x`, `heads/x`, `remotes/x`): git resolves it to another ref than its name says. */
const SHORTHAND = /(^|[\s:+])(tags|heads|remotes)\//
const SHORTHAND_WHY = "Name refs in full (refs/tags/…, refs/heads/…, refs/remotes/…), never by the shorthands tags/, heads/ or remotes/."
/** A fetch that takes tags: the keyword `tag`, `--tag` or `--tags`, `-t`, `-P`, or a refs/tags name. */
const TAG_FETCH = /(^|\s)(tags?|--tag\w*|--prune-tags|-t|-P)(?=\s|$)|refs\/tags/
const FORGE_PAGE = new RegExp(`${FORGE_HOST.replaceAll(".", "\\.")}|github\\.com/[^\\s/]+/flocon`, "i")

const WRITE_TOOLS = new Set(["write", "edit", "patch", "apply_patch", "multiedit"])
const READ_TOOLS = new Set(["read", "glob", "grep", "list", "webfetch", "websearch", "skill", "todowrite", "todoread", "flocon_read", "flocon_status", "flocon_human"])

/** The paths a write-like tool touches, or undefined when they cannot be told. */
export function writtenPaths(input: Input): string[] | undefined {
  const paths = ["path", "filePath", "file_path"].map((k) => input[k]).filter((v): v is string => typeof v === "string")
  for (const key of ["patch", "patchText", "patch_text"]) {
    const patch = input[key]
    if (typeof patch !== "string") continue
    for (const m of patch.matchAll(/^\*\*\* (?:(?:Add|Update|Delete) File|Move to): (.+)$/gm)) paths.push((m[1] ?? "").trim())
  }
  return paths.length ? paths : undefined
}

/** The reason to refuse the call, or undefined to let it run. */
export function check(call: Call, facts: Facts): Reason {
  const command = commandOf(call)
  const forge = command === undefined ? undefined : forgeCommand(command)
  return universal(call, command, forge, facts) ?? role(call, command, forge, facts)
}

// ---------- every agent, the owner's own sessions included ----------

function universal(call: Call, command: string | undefined, forge: ForgeCommand | undefined, facts: Facts): Reason {
  const input = inputOf(call)
  if (!READ_TOOLS.has(call.tool) && APPROVAL_TOKEN.test(JSON.stringify(input))) return "Never write an approval. Approving a commit is a human decision, made on the forge."

  if (WRITE_TOOLS.has(call.tool) && (writtenPaths(input) ?? []).some((p) => STATE_FILE.test(p) && p.includes(".opencode/state"))) return STATE
  if (["read", "grep", "glob", "list"].includes(call.tool)) {
    const paths = ["path", "filePath", "file_path", "pattern", "include"].map((k) => input[k]).filter((v): v is string => typeof v === "string")
    const isPath = call.tool === "grep" ? paths.filter((p) => p !== input.pattern) : paths
    if (isPath.some((p) => CREDENTIALS.test(p))) return CREDENTIAL
    if (call.tool !== "read" && typeof input.path === "string" && isHomeRoot(input.path)) return HOME_SEARCH
  }
  if (call.tool === "webfetch" && typeof input.url === "string" && FORGE_PAGE.test(input.url)) return "Read this repository's issues and PRs with flocon_read: a web page shows what strangers wrote."
  if (command === undefined) return undefined

  if (waits(command)) return WAIT
  if (CREDENTIALS.test(command)) return CREDENTIAL
  if (forge?.kind === "refused") return forge.why
  if (forge?.kind === "write") {
    const why = judgeWrite(forge, facts)
    if (why) return why
  }
  if (STATE_FILE.test(command) && !isReadOnly(command)) return STATE
  for (const segment of segments(command)) {
    const why = universalSegment(segment, call, facts)
    if (why) return why
  }
  // After the git rules, which give their own reasons for a push or a fetch of a tag. A `git` line only stages or reads the
  // script's files: it runs nothing, so the conductor may add them.
  const runsRelease = segments(command).some((s) => RELEASE_PATH.test(s) && !/^git\s/.test(s))
  if (runsRelease && !isReadOnly(command) && !RELEASE.test(command.trim())) return RELEASE_RUN
  if (/refs\/tags|packed-refs/.test(command) && !isReadOnly(command)) return TAG_REF
  return undefined
}

function universalSegment(segment: string, call: Call, facts: Facts): Reason {
  const [program = "", ...args] = segment.split(/\s+/).map((w) => w.replace(/^["']|["']$/g, ""))
  const name = basename(program)
  if (name === "eval") return "eval runs a string that nobody reads here: write the command out."
  if (isShellC(segment)) return "A shell's -c string is judged only when it is written out: no variable, escape or substitution in it."
  if (name === "heavy") {
    // bin/heavy runs its arguments under a lock, not in another way: the command it runs is judged here, as its own.
    for (const inner of segments(segment.replace(/^\S+\s*/, ""))) {
      const why = universalSegment(inner, call, facts)
      if (why) return why
    }
    return undefined
  }
  if (/^python[\d.]*$/.test(name) || /^pip[\d.]*$/.test(name)) return "Run Python through `uv run`, never bare python or pip."
  if (name === "opencode" || name === "claude") return "Agents do not start other agent sessions; dispatch through the subagent tool."
  if (name === "forge-merge") return "The merge call runs only inside bin/merge-pr, after its checks."
  if ((name === "curl" || name === "wget") && FORGE_PAGE.test(segment)) return "Reach the forge only through fj, .opencode/bin/forge-api and the flocon tools."
  if (["grep", "egrep", "rg", "find", "tree", "du", "fd"].includes(name) && args.some(isHomeRoot)) return HOME_SEARCH
  if (name === "rm" && args.some((a) => /^-[a-zA-Z]*[rR]|^--recursive$/.test(a))) return "No recursive removal. Delete named files; the conductor retires worktrees with `git worktree remove`."
  if (name === "docker") return docker(args)
  if (name === "merge-pr") {
    const workdir = inputOf(call).workdir
    if (call.agent !== CONDUCTOR) return "Only the conductor runs bin/merge-pr."
    if (!/^(\.\/)?bin\/merge-pr \d+ [0-9a-f]{40}$/.test(segment)) return "Run it exactly as `bin/merge-pr <pr number> <40-character head sha>`."
    if (typeof workdir === "string" && resolve(facts.root, workdir) !== resolve(facts.root)) return "bin/merge-pr runs only from the main checkout, never a worktree's copy."
  }
  if (name === "release") {
    // The whole line must be the call: a variable, a `cd` or another command would change what the script reads.
    const workdir = inputOf(call).workdir
    if (call.agent !== CONDUCTOR) return "Only the conductor runs bin/release, and only when the owner asked for that release."
    if (commandOf(call)?.trim() !== segment || !RELEASE.test(segment)) return "Run it exactly as `bin/release <X.Y.Z> <40-character sha>`, alone on its line."
    if (typeof workdir === "string" && resolve(facts.root, workdir) !== resolve(facts.root)) return "bin/release runs only from the main checkout, never a worktree's copy."
  }
  // A path computed by the shell can contain spaces, and would hide the subcommand from the rules below.
  if (/^git\s.*-C\s+["']?(\$\(|`)/.test(segment)) return "Give git -C a literal absolute worktree path, not a substitution."
  const git = parseGit(segment)
  return git && universalGit(git)
}

/** Other projects run on this machine: only containers and volumes named `flocon-*` are ours to stop or remove. */
function docker(args: string[]): Reason {
  const verbs = args.filter((a) => !a.startsWith("-"))
  const [first = "", second = ""] = verbs
  const grouped = ["container", "volume", "image", "network", "system", "builder", "buildx", "compose"].includes(first)
  const verb = grouped ? second : first
  if (verb === "prune") return "Never prune docker on this shared machine: other projects' data is in it."
  if (verb === "exec") {
    const container = verbs[grouped ? 2 : 1]
    return container !== undefined && /^flocon-[\w.-]+$/.test(container) ? undefined : "This machine is shared: exec only into containers named `flocon-*`, and a shell there is the container's business."
  }
  if (!["rm", "stop", "kill", "restart", "pause", "rename", "remove"].includes(verb) || first === "compose" || first === "image") return undefined
  const names = verbs.slice(grouped ? 2 : 1)
  return names.length > 0 && names.every((n) => /^flocon-[\w.-]+$/.test(n)) ? undefined : "This machine is shared: stop or remove only containers and volumes named `flocon-*`, by name."
}

function universalGit({ sub, rest }: Git): Reason {
  const has = (option: RegExp) => new RegExp(`(^|\\s)(${option.source})(\\s|=|$)`).test(rest)
  switch (sub) {
    case "rebase":
    case "filter-branch":
    case "filter-repo":
    case "update-ref":
    case "replace":
    case "stash":
    case "clean":
    case "restore":
    case "reflog":
      return `\`git ${sub}\` is not used here: history is append-only, and work in progress is never discarded.`
    case "tag":
      return "Tags are made by bin/release only, when the owner asks for a release. No other `git tag` is used: not to create, move, delete or list one."
    case "reset":
      return has(/--hard|--merge|--keep/) ? "No `git reset --hard`: never discard work." : undefined
    case "commit":
      return has(/--amend|--fixup|--squash/) ? "Add a new commit instead of rewriting one." : undefined
    case "checkout":
    case "switch":
      return has(/--|\.|-f|--force|--discard-changes/) ? `No \`git ${sub}\` that discards changes.` : undefined
    case "add":
      return rest === "" || has(/-A|--all|-u|--update|\.|\*|:\//) ? "Stage explicit paths only: `git -C <worktree> add <path> ...`." : undefined
    case "branch":
      return has(/-D|-M|-C|--force|-f/) ? "No forced branch deletion, rename or copy." : undefined
    case "worktree":
      return /^prune\b/.test(rest) || has(/--force|-f/) ? "Remove worktrees one at a time with `git worktree remove <path>`; never prune or force." : undefined
    case "config":
      return /^(--get|--get-all|--list|-l|get|list)\b/.test(rest) ? undefined : "Git configuration is the owner's."
    case "fetch":
      if (/\bpull\//.test(rest)) return "Do not fetch PR refs: anyone can put code there."
      // A fetch of tags writes local tags, which are bin/release's to make: `--tags`, `--tag`, the keyword `tag`, and a refspec.
      if (TAG_FETCH.test(rest)) return "Fetch no tags into this checkout: a tag is made by bin/release only."
      return SHORTHAND.test(rest) ? SHORTHAND_WHY : undefined
    case "push": {
      const branch = /^(?:-u\s+|--set-upstream\s+)?origin\s+([A-Za-z0-9][\w./-]*)$/.exec(rest)?.[1]
      // A name that looks like a release tag, or a shorthand of a ref, is not a branch: git resolves those to tags or refs.
      return branch !== undefined && !PROTECTED_BRANCHES.has(branch) && branch !== "HEAD" && !branch.startsWith("refs/") && !/^v\d/.test(branch) && !SHORTHAND.test(branch)
        ? undefined
        : "Push only a feature branch, exactly `git -C <worktree> push -u origin <branch>`: no force, deletion, tag, refspec, develop or main."
    }
    case "pull":
      return new RegExp(`^--ff-only(\\s+origin\\s+${BASE_BRANCH})?$`).test(rest) ? undefined : "Only `git -C <main checkout> pull --ff-only` is used."
    default:
      return undefined
  }
}

// ---------- roles ----------

const HEAVY_CARGO = /^cargo(\s+\+\S+)?\s+(b|build|c|check|t|test|r|run|bench|clippy|doc|d|install|nextest|fuzz|miri)\b/

function role(call: Call, command: string | undefined, forge: ForgeCommand | undefined, facts: Facts): Reason {
  const { agent, tool } = call
  if (agent !== CONDUCTOR && !WRITERS.has(agent) && !READERS.has(agent)) return undefined
  if (tool === "execute") return "The execute tool is not part of this harness: its scripts reach the network and other tools without these rules."
  if (tool === "question") return "Never block on a question. The conductor opens a `human` issue; other roles put the question in their report."
  if (command !== undefined) {
    const parts = segments(command)
    // A build inside `bin/heavy bash -c '…'` runs under the lock: only what runs outside it is judged here.
    if (segments(outsideHeavy(command)).some((s) => HEAVY_CARGO.test(s))) return "This machine is shared: run builds, tests and benchmarks through `bin/heavy`, for example `bin/heavy cargo test`."
    if (mentionsGh(command, parts) && !(agent === CONDUCTOR && githubRead(command))) {
      return agent === CONDUCTOR
        ? "GitHub only mirrors this repository. The conductor reads its packaging runs and nothing else: `gh run list -R OffworldNexus/flocon --event push --branch develop --workflow packages.yml`, then `gh run view <id> -R OffworldNexus/flocon` on an id from that list, with no log, no browser and no other option."
        : "GitHub only mirrors this repository. Issues, PRs and checks are on the forge."
    }
  }
  if (agent === CONDUCTOR) return conductor(call, command, forge, facts)
  if (WRITERS.has(agent)) return writer(call, command, forge, facts)
  return reader(call, command, forge)
}

function conductor(call: Call, command: string | undefined, forge: ForgeCommand | undefined, facts: Facts): Reason {
  const { tool } = call
  if (tool === "flocon_claim" || tool === "flocon_status") return undefined
  if (facts.lease !== "current") {
    if (READ_TOOLS.has(tool) || (command !== undefined && isReadOnly(command) && forge?.kind !== "write")) return undefined
    return facts.lease === "obsolete"
      ? "This conductor session is obsolete: a newer one holds the lease. Do not write, dispatch, push or merge. End your turn."
      : "This session does not hold the conductor's lease. Run /start first."
  }
  if (tool === "flocon_verdict") return "Only a dispatched reviewer records a verdict."
  if (tool === "subagent") return dispatch(inputOf(call), facts)
  if (WRITE_TOOLS.has(tool)) {
    const state = resolve(facts.root, ".opencode", "state")
    const paths = writtenPaths(inputOf(call))
    return paths?.every((p) => inside(state, resolve(facts.root, p))) ? undefined : "The conductor never edits the repository. Write bodies and messages under .opencode/state/, and dispatch an implementer for changes."
  }
  for (const segment of command === undefined ? [] : segments(command)) {
    if (!/^git\b/.test(segment)) continue
    const git = parseGit(segment)
    const changes = git ? ["add", "commit", "push", "merge"].includes(git.sub) : /\s(add|commit|push|merge)(\s|$)/.test(segment)
    if (!changes) continue
    const literal = `Use the literal absolute worktree path: \`git -C ${facts.root}/.worktrees/<n>-<slug> ${git?.sub ?? "commit"} ...\`, never the main checkout, a variable or \`~\`.`
    if (!git?.dir || UNRESOLVED.test(git.dir) || !inside(resolve(facts.root, ".worktrees"), resolve(facts.root, git.dir))) return literal
    const branch = basename(resolve(facts.root, git.dir))
    if (git.sub === "push" && git.rest.split(/\s+/).at(-1) !== branch) return `Push the worktree's own branch: \`git -C ${git.dir} push -u origin ${branch}\`.`
  }
  return undefined
}

const GIT_WRITES = new Set(["add", "commit", "push", "merge", "worktree", "checkout", "switch", "pull", "cherry-pick", "revert", "am", "apply", "branch", "reset", "rm", "mv"])

function writer(call: Call, command: string | undefined, forge: ForgeCommand | undefined, facts: Facts): Reason {
  const { tool, sessionID } = call
  if (tool === "subagent") return inputOf(call).agent === "explore" ? undefined : "Writers may dispatch only the read-only explore agent."
  if (["flocon_verdict", "flocon_claim", "flocon_pause"].includes(tool)) return "That tool is not for writers."
  if (forge?.kind === "write") return "Only the conductor writes to the forge. Put what it should post in your report."
  if (command !== undefined) {
    return segments(command).some((s) => GIT_WRITES.has(parseGit(s)?.sub ?? "")) ? "The conductor owns git history. Leave changes uncommitted and list them under FILES in your report." : undefined
  }
  if (WRITE_TOOLS.has(tool)) {
    const bound = facts.boundWorktree(sessionID)
    const paths = writtenPaths(inputOf(call))
    if (bound === undefined) return "This session is bound to no worktree, so it edits nothing. The conductor must dispatch it with ISSUE and WORKTREE."
    if (!paths?.every((p) => inside(bound, resolve(bound, p)))) return `Edit files only inside your worktree (${bound}), by absolute path.`
  }
  return undefined
}

function reader(call: Call, command: string | undefined, forge: ForgeCommand | undefined): Reason {
  const { tool } = call
  if (tool === "subagent") return "Reviewers work alone, in one pass."
  if (WRITE_TOOLS.has(tool)) return "Reviewers never edit. Report findings; the writer corrects them."
  if (["flocon_claim", "flocon_pause"].includes(tool)) return "That tool is the conductor's."
  if (forge?.kind === "write") return "Only the conductor writes to the forge."
  if (command !== undefined && !isReadOnly(command)) return "The reviewer may only read (git diff/log/show/status, file viewers) and run bin/check, `bin/heavy cargo test` or `bun test`. Redirections, substitutions and writes are refused."
  return undefined
}
