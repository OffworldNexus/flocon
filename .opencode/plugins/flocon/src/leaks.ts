/**
 * This repository is public: no path of someone's machine and no private name may be committed.
 *
 * Machine paths are recognised by shape. Private names cannot be listed here, because the list would be the leak: they
 * are regular expressions, one per line, in a file outside the repository (`~/.config/flocon/private-names`, or the path
 * in FLOCON_PRIVATE_NAMES). Where it is missing, CI for one, only machine paths are checked.
 *
 *   bun .opencode/plugins/flocon/src/leaks.ts <repository root>
 */
import { execFileSync } from "node:child_process"
import { existsSync, lstatSync, readFileSync } from "node:fs"
import { homedir } from "node:os"
import { join, resolve } from "node:path"

/** A home directory of a named user. */
const MACHINE_PATH = /\/(?:home|Users)\/[A-Za-z0-9_]/

export function parsePatterns(text: string): RegExp[] {
  return text
    .split("\n")
    .map((l) => l.trim())
    .filter((l) => l !== "" && !l.startsWith("#"))
    .map((l) => new RegExp(l, "i"))
}

/** `path:line: what`, for the path itself and for each line. A private name is not repeated in the report. */
export function findLeaks(files: Iterable<{ path: string; text: string }>, names: readonly RegExp[]): string[] {
  const found: string[] = []
  for (const { path, text } of files) {
    if (names.some((n) => n.test(path))) found.push(`${path}: private name in the path`)
    text.split("\n").forEach((line, i) => {
      if (MACHINE_PATH.test(line)) found.push(`${path}:${i + 1}: machine path`)
      if (names.some((n) => n.test(line))) found.push(`${path}:${i + 1}: private name`)
    })
  }
  return found
}

/** Tracked and new files, ignored ones left out: what a commit could contain. */
function* committable(root: string): Generator<{ path: string; text: string }> {
  const list = execFileSync("git", ["-C", root, "ls-files", "-z", "--cached", "--others", "--exclude-standard"], { encoding: "utf8", maxBuffer: 64 << 20 })
  for (const path of new Set(list.split("\0").filter(Boolean))) {
    const file = join(root, path)
    if (!existsSync(file) || !lstatSync(file).isFile()) continue
    const text = readFileSync(file, "utf8")
    yield { path, text: text.includes("\0") ? "" : text }
  }
}

if (import.meta.main) {
  const root = resolve(process.argv[2] ?? ".")
  const list = process.env.FLOCON_PRIVATE_NAMES ?? join(homedir(), ".config", "flocon", "private-names")
  const names = existsSync(list) ? parsePatterns(readFileSync(list, "utf8")) : []
  const found = findLeaks(committable(root), names)
  for (const line of found) console.error(`leak: ${line}`)
  if (found.length) process.exit(1)
  console.log(`leaks: none (${names.length ? `${names.length} private names checked` : "no private-names file here: machine paths only"})`)
}
