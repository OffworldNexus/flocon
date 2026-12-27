/**
 * What the conductor may dispatch: at most MAX_WRITERS running writers, one writer per worktree, reviews only on a tree
 * nobody writes to, no work on an issue that is untrusted or meant for a human, and the model ladder (config.ts).
 */
import { isAbsolute, relative, resolve } from "node:path"
import { BASE_BRANCH, DISPATCHABLE, ESCALATION_MODEL, IMPLEMENTER, LABEL_HUMAN, MAX_READERS, MAX_WRITERS, MODEL_OF, READERS, WRITERS } from "./config.ts"
import type { Facts } from "./policy.ts"

export interface WorktreeOwner {
  sessionID: string
  agent: string
  running: boolean
  /** What the harness saw it work with; undefined until its first step. */
  model?: string
}

export interface Brief {
  issue?: number
  worktree?: string
  /** A session that the subagent tool reported unknown. */
  replaces?: string
  /** The implementer session whose failed attempt this new session takes over. */
  escalates?: string
}

export function inside(parent: string, child: string): boolean {
  const rel = relative(resolve(parent), resolve(child))
  return rel !== "" && rel !== ".." && !rel.startsWith("../") && !isAbsolute(rel)
}

/** The header lines of a dispatch: `ISSUE: #12`, `WORKTREE: /abs/path`, `REPLACES: ses_...`, `ESCALATES: ses_...`. */
export function parseBrief(prompt: string): Brief {
  const line = (key: string) => new RegExp(`^\\s*${key}:\\s*(.+?)\\s*$`, "im").exec(prompt)?.[1]
  const session = (key: string) => {
    const value = line(key)
    return value && /^ses_[A-Za-z0-9]+$/.test(value) ? value : undefined
  }
  const issue = /^#?(\d+)$/.exec(line("ISSUE") ?? "")?.[1]
  return { issue: issue ? Number(issue) : undefined, worktree: line("WORKTREE"), replaces: session("REPLACES"), escalates: session("ESCALATES") }
}

const text = (v: unknown): string | undefined => (typeof v === "string" && v !== "" ? v : undefined)

export function dispatch(record: Record<string, unknown>, facts: Facts): string | undefined {
  const agent = text(record.agent) ?? ""
  if (!DISPATCHABLE.has(agent)) return `The conductor dispatches only ${[...DISPATCHABLE].join(", ")}.`
  const model = text(record.model)
  if (!WRITERS.has(agent) && !READERS.has(agent)) return model ? "Dispatch it without `model`." : undefined

  const brief = parseBrief(text(record.prompt) ?? "")
  const resume = text(record.sessionID)
  const wrongModel = modelProblem(agent, model, resume, brief)
  if (wrongModel) return wrongModel

  if (!brief.issue) return "The brief must include `ISSUE: #<n>`."
  if (!brief.worktree) return "The brief must include `WORKTREE: <absolute path under .worktrees/>`."
  const worktree = resolve(facts.root, brief.worktree)
  if (!inside(resolve(facts.root, ".worktrees"), worktree)) return "WORKTREE must be a directory under .worktrees/ of the main checkout."
  if (!facts.worktreeExists(worktree)) return `${worktree} does not exist. Create it first: \`git -C ${facts.root} worktree add -b <n>-<slug> .worktrees/<n>-<slug> origin/${BASE_BRANCH}\`.`
  if (!facts.target) return `Issue #${brief.issue} cannot be read from the forge, so nobody is dispatched on it. End your turn: the autopilot raises it again.`
  if (!facts.target.trusted) return `Issue #${brief.issue} was opened by someone outside APPROVERS: it is not work. The owner sees it in /human.`
  if (facts.target.labels.includes(LABEL_HUMAN)) return `Issue #${brief.issue} is labelled ${LABEL_HUMAN}: it is meant for a human, and no agent works on it.`

  const owners = facts.worktreeOwners(worktree)
  const runningWriter = owners.find((o) => o.running && WRITERS.has(o.agent))
  if (READERS.has(agent)) {
    if (runningWriter) return `A writer (${runningWriter.sessionID}) is still running in ${worktree}. Review only a frozen tree: its report will wake you.`
    if (facts.readersRunning >= MAX_READERS) return `${MAX_READERS} reviews are already running. End your turn; their reports wake you.`
    return undefined
  }

  const runningReader = owners.find((o) => o.running && READERS.has(o.agent))
  if (runningReader) return `A reviewer (${runningReader.sessionID}) is reading ${worktree}. Its report will wake you; nobody writes there before.`
  const taken = ownership(agent, worktree, owners, runningWriter, resume, brief, facts)
  if (taken) return taken
  if (facts.writersRunning >= MAX_WRITERS) return `All ${MAX_WRITERS} writer lanes are busy. End your turn; a report will wake you.`
  return undefined
}

/** A model is forced only to escalate, in a new session, so a stray `model` never routes work to a more expensive one. */
function modelProblem(agent: string, model: string | undefined, resume: string | undefined, brief: Brief): string | undefined {
  if (model === undefined) return brief.escalates ? `ESCALATES needs \`model: ${ESCALATION_MODEL}\` on the dispatch.` : undefined
  if (agent !== IMPLEMENTER || model !== ESCALATION_MODEL) return `A model is set only to escalate an implementer to ${ESCALATION_MODEL}. Every other dispatch runs the model of its agent file.`
  if (resume) return "A session keeps its model. To change it, start a new session with `ESCALATES: <the failed session>`."
  if (!brief.escalates) return "`model` is only for an escalation: add `ESCALATES: <session id of the failed attempt>` to the brief."
  return undefined
}

function ownership(agent: string, worktree: string, owners: WorktreeOwner[], runningWriter: WorktreeOwner | undefined, resume: string | undefined, brief: Brief, facts: Facts): string | undefined {
  const latest = owners.find((o) => o.agent === agent)
  if (resume) {
    if (facts.sessionRunning(resume)) return `${resume} is already running. Its report will wake you.`
    if (runningWriter) return `${worktree} already has a running writer (${runningWriter.sessionID}).`
    const bound = facts.boundWorktree(resume)
    if (bound !== undefined && bound !== worktree) return `${resume} works in ${bound}, not in ${worktree}.`
    if (latest && latest.sessionID !== resume && owners.some((o) => o.sessionID === resume)) return `${resume} was superseded by ${latest.sessionID} in ${worktree}: resume ${latest.sessionID}.`
    return undefined
  }
  if (runningWriter) return `${worktree} already has a running writer (${runningWriter.sessionID}). One writer per worktree.`
  if (!brief.escalates) {
    if (!latest || brief.replaces === latest.sessionID) return undefined
    return `${worktree} belongs to ${agent} session ${latest.sessionID}. Resume it with sessionID ${latest.sessionID}. Only if the subagent tool reports it unknown, start a new one with the line \`REPLACES: ${latest.sessionID}\`.`
  }
  if (brief.replaces) return "ESCALATES and REPLACES cannot be combined: one names an attempt that failed, the other a session that is lost."
  if (latest?.sessionID !== brief.escalates) return `ESCALATES must name the latest ${agent} session of ${worktree} (${latest?.sessionID ?? "there is none"}).`
  if (latest.model === ESCALATION_MODEL) return `${latest.sessionID} already ran on ${latest.model}. The next rung is the expert: dispatch \`expert\` into this worktree.`
  if (latest.model === undefined) return `The harness has not seen which model ${latest.sessionID} runs on, so it cannot tell which rung failed. Resume that session once so that a step is recorded, then escalate.`
  if (latest.model !== MODEL_OF[IMPLEMENTER]) return `${latest.sessionID} ran on "${latest.model}", which is not a rung of the ladder (${MODEL_OF[IMPLEMENTER]}, then ${ESCALATION_MODEL}). Ask the owner rather than escalate on a guess.`
  return undefined
}
