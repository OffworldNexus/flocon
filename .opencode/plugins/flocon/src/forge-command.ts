/**
 * Which `fj` and `forge-api` commands run. Default deny: a call is one of the shapes below, alone on its line, or refused.
 *
 *  - Reading issues and PRs goes through the `flocon_read` tool, which leaves out what untrusted people wrote. The raw
 *    readers (`fj issue view`, `forge-api .../issues/12`) would put that text in front of a model, so they are refused.
 *  - A body always comes from a file, so that the policy can check it before it is public: it must carry the agent marker
 *    (without it the harness would take an agent's comment for the owner's answer) and no approval line.
 *  - Nothing here merges, reviews, deletes, or touches settings, secrets, labels of the repository or accounts.
 */
import { isAbsolute } from "node:path"
import { AGENT_MARKER, BASE_BRANCH, FORGE_HOST, HUMAN_ONLY_LABELS, LABEL_HUMAN, REPO } from "./config.ts"
import { isMarked } from "./trust.ts"
import { segments, type Word, words } from "./shell.ts"

export type ForgeCommand =
  | { kind: "read" }
  | {
      kind: "write"
      action: "create" | "comment" | "labels" | "title" | "body" | "close" | "depend" | "milestone"
      on: "issue" | "pr"
      /** The issue or PR written to; undefined for a new one. */
      target?: number
      bodyFile?: string
      addLabels: string[]
      removeLabels: string[]
      /** For a new PR. */
      head?: string
      /** For `milestone`: the id of the milestone the issue is given. */
      milestone?: number
    }
  | { kind: "refused"; why: string }

const refused = (why: string): ForgeCommand => ({ kind: "refused", why })
const NUMBER = /^[1-9]\d*$/

const SHAPES = `Allowed, one per command, with -H ${FORGE_HOST} and -R origin: issue create|comment|close|depend|edit, issue depend list, pr create|comment|close|edit|status; and .opencode/bin/forge-milestone <issue> <milestone id>. See the forge section of the flocon-workflow skill.`
const READ_TOOL = "Read issues and PRs with the flocon_read tool, and lists with flocon_status: they leave out what people outside APPROVERS wrote."

/** Endpoints with nothing a stranger can write in them. */
const API_READS = new RegExp(`^/user$|^/repos/${REPO}/(commits/[\\w.-]+/status|labels|branches|milestones)(\\?limit=\\d+)?$`)

const callsFj = (segment: string) => /^(\S*\/)?fj(\s|$)/.test(segment)
const callsApi = (segment: string) => /^(\S*\/)?forge-api(\s|$)/.test(segment)
const callsMilestone = (segment: string) => /^(\S*\/)?forge-milestone(\s|$)/.test(segment)
const MILESTONE = "forge-milestone takes an issue number and a milestone id, both positive, and nothing else on the line: `.opencode/bin/forge-milestone 12 13`."

/** `forge-milestone <issue> <milestone id>`, alone on its line: the one way to set a milestone (fj has no working option). */
function milestone(command: string, parts: readonly string[]): ForgeCommand {
  const line = words(command)
  const [program, issue, id, ...rest] = line ?? []
  const number = (w: unknown) => (typeof w === "string" && NUMBER.test(w) ? Number(w) : undefined)
  const target = number(issue)
  const milestoneId = number(id)
  if (parts.length !== 1 || typeof program !== "string" || !/(^|\/)forge-milestone$/.test(program) || rest.length > 0) return refused(MILESTONE)
  if (target === undefined || milestoneId === undefined) return refused(MILESTONE)
  return { kind: "write", action: "milestone", on: "issue", target, milestone: milestoneId, addLabels: [], removeLabels: [] }
}

/** The forge command a shell line makes, or undefined when it makes none. */
export function forgeCommand(command: string): ForgeCommand | undefined {
  const parts = segments(command)
  for (const part of parts.filter(callsApi)) {
    const path = words(part)?.[1]
    if (typeof path !== "string" || !API_READS.test(path)) return refused(`Through forge-api, agents read only commit statuses, labels, branches and milestones. ${READ_TOOL}`)
  }
  if (parts.some(callsMilestone)) return milestone(command, parts)
  // Also behind `bash -c`, a substitution or a quote. A search for the words is told apart by its own command.
  const hidden = /(?:-c\s+["']|\$\(|`)\s*(?:\S*\/)?fj\s/.test(command)
  if (!parts.some(callsFj) && !hidden) return parts.some(callsApi) ? { kind: "read" } : undefined
  const line = words(command)
  if (!line || line[0] !== "fj") return refused(`Run one plain fj command alone: no other command, pipe, variable or substitution on the line. ${SHAPES}`)
  return parse(line.slice(1))
}

/** Takes `-x value` pairs out of the words; `undefined` when a flag has no value. */
function options(line: readonly Word[]): { flags: [string, Word][]; rest: Word[] } | undefined {
  const flags: [string, Word][] = []
  const rest: Word[] = []
  for (let i = 0; i < line.length; i++) {
    const word = line[i] as Word
    if (typeof word === "string" && word.startsWith("-")) {
      const value = line[++i]
      if (value === undefined) return undefined
      flags.push([word, value])
    } else rest.push(word)
  }
  return { flags, rest }
}

function parse(line: readonly Word[]): ForgeCommand {
  const split = options(line)
  if (!split) return refused(SHAPES)
  const { rest } = split
  const flags = split.flags.filter(([name, value]) => !((name === "-H" && value === FORGE_HOST) || (name === "-R" && value === "origin") || (name === "--style" && value === "minimal")))
  const [on, action, ...args] = rest
  if (on !== "issue" && on !== "pr") return refused(SHAPES)
  if (action === "merge") return refused("PRs are merged only by the conductor through `bin/merge-pr <pr> <head sha>`.")
  if (action === "view" || action === "search") return refused(READ_TOOL)

  const only = (...names: string[]) => flags.every(([name]) => names.includes(name))
  const value = (name: string): string | undefined => {
    const found = flags.filter(([n]) => n === name)
    return found.length === 1 && typeof found[0]?.[1] === "string" ? found[0][1] : undefined
  }
  const number = (w: Word | undefined) => (typeof w === "string" && NUMBER.test(w) ? Number(w) : undefined)
  const write = (over: Partial<Extract<ForgeCommand, { kind: "write" }>> & { action: Extract<ForgeCommand, { kind: "write" }>["action"] }): ForgeCommand => ({ kind: "write", on, addLabels: [], removeLabels: [], ...over })

  if (action === "create") {
    const bodyFile = value("--body-file")
    if (args.length !== 1 || typeof args[0] !== "string" || bodyFile === undefined) return refused(`fj ${on} create takes --body-file <absolute path> and one quoted title.`)
    // No --milestone: the installed fj drops it without an error. The conductor sets a milestone with forge-milestone.
    if (on === "issue") return only("--body-file") ? write({ action, bodyFile }) : refused(SHAPES)
    const head = value("--head")
    if (!only("--body-file", "--base", "--head") || value("--base") !== BASE_BRANCH || head === undefined) return refused(`fj pr create takes --base ${BASE_BRANCH} --head <branch> --body-file <absolute path> "<title>".`)
    return write({ action, bodyFile, head })
  }

  if (on === "pr" && action === "status") return args.length === 1 && number(args[0]) && only() ? { kind: "read" } : refused(SHAPES)

  if (on === "issue" && action === "depend") {
    const [how, ...ids] = args
    const [target, ...blockers] = ids.map(number)
    if (target === undefined || blockers.includes(undefined) || !only()) return refused(SHAPES)
    if (how === "list" && blockers.length === 0) return { kind: "read" }
    if ((how === "add" || how === "remove") && blockers.length > 0) return write({ action, target })
    return refused(SHAPES)
  }

  const target = number(args[0])
  if (target === undefined) return refused(SHAPES)
  if (action === "comment") {
    const bodyFile = value("--body-file")
    return args.length === 1 && bodyFile !== undefined && only("--body-file") ? write({ action, target, bodyFile }) : refused(`fj ${on} comment takes the number and --body-file <absolute path>; a comment is never written inline.`)
  }
  if (action === "close") return args.length === 1 && only() ? write({ action, target }) : refused(SHAPES)
  if (action === "edit") {
    const [, what, text] = args
    if (what === "labels" && args.length === 2 && flags.length > 0 && only("-a", "--add", "-r", "--rm") && flags.every(([, v]) => typeof v === "string")) {
      const labels = (...names: string[]) => flags.filter(([n]) => names.includes(n)).map(([, v]) => v as string)
      return write({ action: "labels", target, addLabels: labels("-a", "--add"), removeLabels: labels("-r", "--rm") })
    }
    if (what === "title" && args.length === 3 && typeof text === "string" && only()) return write({ action: "title", target })
    if (what === "body" && args.length === 3 && typeof text === "object" && only()) return write({ action: "body", target, bodyFile: text.cat })
    return refused(`fj ${on} edit <n> takes: labels -a <label> -r <label>; title "<title>"; body "$(cat <absolute path>)".`)
  }
  return refused(SHAPES)
}

/** What the forge says about the issue or PR a command or a dispatch is about, read just before deciding. */
export interface Target {
  trusted: boolean
  /** A pull request, which is not given a milestone. */
  pull?: boolean
  labels: string[]
  /** An agent asked on it (its body carries the marker) and a human commented since. */
  answered: boolean
}

export interface WriteFacts {
  /** The text of a file, or undefined when it cannot be read. */
  fileText(path: string): string | undefined
  /** Undefined when the forge could not be read. */
  target: Target | undefined
}

const APPROVAL = /\/approve\s+[0-9a-f]{7,64}\b/i

/** Why this write is refused, or undefined. */
export function judgeWrite(write: Extract<ForgeCommand, { kind: "write" }>, facts: WriteFacts): string | undefined {
  if (write.bodyFile !== undefined) {
    if (!isAbsolute(write.bodyFile)) return "Give the body file by its absolute path."
    const text = facts.fileText(write.bodyFile)
    if (text === undefined) return `${write.bodyFile} cannot be read. Write the body to that file first, with the write tool.`
    if (!isMarked(text)) return `Everything an agent writes on the forge has the line \`${AGENT_MARKER}\`: without it, it would pass for the owner's words. Add it to ${write.bodyFile}.`
    if (APPROVAL.test(text)) return "Never write an approval. Approving a commit is a human decision, made on the forge."
    if (write.on === "pr" && write.action !== "comment") {
      const issue = /^(\d+)-[a-z0-9-]+$/.exec(write.head ?? "")?.[1]
      if (write.action === "create" && issue === undefined) return "The branch of a PR is `<issue number>-<slug>`."
      const closes = [...text.matchAll(/\bCloses #(\d+)\b/g)].map((m) => m[1])
      if (closes.length !== 1 || (issue !== undefined && closes[0] !== issue)) return `The body of a PR closes its one issue: \`Closes #${issue ?? "<n>"}\`.`
    }
  }
  if (write.target === undefined) return undefined
  const { target } = facts
  if (!target) return `#${write.target} cannot be read from the forge, so nothing is written to it. Go on with other work.`
  if (!target.trusted) return `#${write.target} was opened by someone outside APPROVERS. Agents do not act on it: the owner sees it in /human.`
  if (write.action === "milestone" && target.pull) return `#${write.target} is a pull request: a milestone is set on its issue, never on a pull request.`
  const kept = write.removeLabels.filter((l) => HUMAN_ONLY_LABELS.has(l))
  if (kept.length > 0) return `Only a human removes ${kept.join(", ")}.`
  if (write.action === "close" && target.labels.includes(LABEL_HUMAN) && !target.answered) {
    return `#${write.target} is labelled ${LABEL_HUMAN}: an agent closes it only when an agent opened it as a question and a human has answered there.`
  }
  return undefined
}
