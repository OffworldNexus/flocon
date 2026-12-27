/**
 * GitHub only mirrors this repository. The conductor reads one thing there: the runs of the packaging workflow on develop,
 * to see whether what a merge built, and the hand-over to the publisher, went through. It never reads a log, because a log
 * carries text that a stranger's pull request can write, and it never reaches another command, host or repository.
 *
 * A list is only of the develop pushes of packages.yml: the runs of a fork's pull request show the stranger's title, branch
 * and job names. A view is only of a run id taken from such a list. The command must be one plain call: not through a
 * shell, a conditional or a substitution, and with `-R OffworldNexus/flocon` exactly once. Anything else is refused,
 * including the variables gh reads (GH_REPO, GH_HOST, GH_TOKEN), `--jq` or `--template` (their `$ENV` would show the token),
 * and a path to gh itself.
 */
import { REPO } from "./config.ts"
import { words } from "./shell.ts"

/** The flags each command takes, and their long names. A value is the next word, or follows `=` in the long form. */
const LIST = new Map<string, "value" | "flag">([
  ["-R", "value"],
  ["--repo", "value"],
  ["-L", "value"],
  ["--limit", "value"],
  ["-b", "value"],
  ["--branch", "value"],
  ["-w", "value"],
  ["--workflow", "value"],
  ["-e", "value"],
  ["--event", "value"],
])
const VIEW = new Map<string, "value" | "flag">([
  ["-R", "value"],
  ["--repo", "value"],
  ["--exit-status", "flag"],
])
const LONG: Record<string, string> = { "-R": "--repo", "-L": "--limit", "-b": "--branch", "-w": "--workflow", "-e": "--event" }

const PACKAGES = "packages.yml"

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

  const values = new Map<string, string[]>()
  const positional: string[] = []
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
    const key = LONG[name] ?? name
    values.set(key, [...(values.get(key) ?? []), value])
  }

  // Every occurrence of a flag must agree: gh takes the last one, and the reader must see the same thing as gh does.
  const every = (key: string, test: (v: string) => boolean) => {
    const found = values.get(key) ?? []
    return found.length > 0 && found.every(test)
  }
  if (!every("--repo", (v) => v === REPO) || (values.get("--repo") ?? []).length !== 1) return false
  if (line[2] === "view") return positional.length === 1 && /^\d+$/.test(positional[0] ?? "")
  return (
    positional.length === 0 &&
    every("--branch", (v) => v === "develop") &&
    every("--workflow", (v) => v === PACKAGES) &&
    every("--event", (v) => v === "push") &&
    (values.get("--limit") ?? []).every((v) => /^[1-9]\d{0,2}$/.test(v))
  )
}
