/**
 * GitHub only mirrors this repository. The conductor reads one thing there: the packaging runs, to see whether what a merge
 * built and the publisher's hand-over went through. It never reads a log, because a log carries text that a stranger's
 * pull request can write, and it never reaches another command, host or repository.
 *
 * The command must be one plain `gh run list` or `gh run view`, with `-R OffworldNexus/flocon` exactly once. Anything else
 * is refused, including the environment variables gh reads (GH_REPO, GH_HOST, GH_TOKEN), a `--jq` or `--template` (their
 * `$ENV` would show the token), and a path to gh itself.
 */
import { REPO } from "./config.ts"
import { words } from "./shell.ts"

const LIST = new Map<string, "value" | "flag">([
  ["-R", "value"],
  ["--repo", "value"],
  ["-L", "value"],
  ["--limit", "value"],
  ["-b", "value"],
  ["--branch", "value"],
  ["-w", "value"],
  ["--workflow", "value"],
])
const VIEW = new Map<string, "value" | "flag">([
  ["-R", "value"],
  ["--repo", "value"],
  ["--exit-status", "flag"],
])

/** Whether a shell line calls gh: as a command, behind a wrapper, or inside `bash -c` or a substitution. */
export function mentionsGh(command: string, segments: readonly string[]): boolean {
  return segments.some((s) => /^(\S*\/)?gh(\s|$)/.test(s)) || /(?:-c\s+["']|\$\(|`)\s*(?:\S*\/)?gh\s/.test(command)
}

/** Whether the whole command is one allowed gh read of this repository's runs. */
export function githubRead(command: string): boolean {
  if (/\bGH_|\bGITHUB_/.test(command)) return false
  const line = words(command)
  if (line === undefined || line[0] !== "gh" || line[1] !== "run") return false
  const kinds = line[2] === "list" ? LIST : line[2] === "view" ? VIEW : undefined
  if (kinds === undefined) return false

  const repos: string[] = []
  const positional: string[] = []
  const values = new Map<string, string>()
  for (let i = 3; i < line.length; i++) {
    const word = line[i]
    if (typeof word !== "string") return false
    if (!word.startsWith("-")) {
      positional.push(word)
      continue
    }
    const eq = word.startsWith("--") ? word.indexOf("=") : -1
    const name = eq === -1 ? word : word.slice(0, eq)
    const inline = eq === -1 ? undefined : word.slice(eq + 1)
    const kind = kinds.get(name)
    if (kind === undefined) return false
    if (kind === "flag") {
      if (inline !== undefined) return false
      continue
    }
    const value = inline ?? line[++i]
    if (typeof value !== "string" || value === "" || value.startsWith("-")) return false
    if (name === "-R" || name === "--repo") repos.push(value)
    else values.set(name, value)
  }

  if (repos.length !== 1 || repos[0] !== REPO) return false
  if (line[2] === "view") return positional.length === 1 && /^\d+$/.test(positional[0] ?? "")
  const limit = values.get("-L") ?? values.get("--limit")
  return positional.length === 0 && (limit === undefined || /^[1-9]\d{0,2}$/.test(limit))
}
