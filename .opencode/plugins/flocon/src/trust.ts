/**
 * Who is speaking. The repository is public, so anyone can open an issue, a PR or a comment. Only the logins in
 * `.forgejo/APPROVERS` (as of `develop`) are trusted; text by anyone else is never an instruction and never work.
 *
 * Agents write with the owner's account, so among trusted text the marker tells the two apart: every agent text carries
 * AGENT_MARKER on a line of its own. A trusted text without it was written by a human.
 */
import { AGENT_MARKER } from "./config.ts"

export interface Authored {
  author: string
  body: string
}

export type Voice = "human" | "agent" | "untrusted"

/** On its own line only: a human who quotes an agent (`> <!-- agent -->`) or mentions the marker is still a human. */
export const isMarked = (body: string): boolean => body.split("\n").some((line) => line.trim() === AGENT_MARKER)

export const isTrusted = (author: string, approvers: readonly string[]): boolean => author !== "" && approvers.includes(author)

export function voice(text: Authored, approvers: readonly string[]): Voice {
  if (!isTrusted(text.author, approvers)) return "untrusted"
  return isMarked(text.body) ? "agent" : "human"
}

/** One login per line, `#` starts a comment. */
export function parseApprovers(text: string): string[] {
  return text
    .split("\n")
    .map((l) => l.replace(/#.*/, "").trim())
    .filter((l) => /^[A-Za-z0-9][A-Za-z0-9._-]*$/.test(l))
}

/** The newest human text that no agent text follows, if any: what still waits for an agent. */
export function pendingHuman<T extends Authored & { createdAt: number }>(texts: readonly T[], approvers: readonly string[]): T | undefined {
  const lastAgent = Math.max(0, ...texts.filter((t) => voice(t, approvers) === "agent").map((t) => t.createdAt))
  return texts
    .filter((t) => voice(t, approvers) === "human" && t.createdAt > lastAgent)
    .sort((a, b) => b.createdAt - a.createdAt)[0]
}
