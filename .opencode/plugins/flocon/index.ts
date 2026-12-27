/**
 * Flocon's harness plugin: composition root, loaded by OpenCode from `.opencode/plugins/flocon`.
 *
 *  - Every tool call of a session in this checkout goes through `Autopilot.beforeTool` (src/policy.ts). A refusal is
 *    thrown, so the model reads the reason and goes on.
 *  - OpenCode's session events feed the lanes and the autopilot (src/lanes.ts, src/autopilot.ts).
 *  - Tools: flocon_claim, flocon_pause, flocon_status, flocon_human, flocon_read, flocon_lane and flocon_verdict.
 *
 * The copy inside a worktree stays inert: only the main checkout's reviewed copy governs. Loading the same checkout twice
 * (a reload) stops the first instance.
 */
import { Plugin } from "@opencode/plugin"
import { execFile } from "node:child_process"
import { join, resolve, sep } from "node:path"
import { fileURLToPath } from "node:url"
import { promisify } from "node:util"
import { Autopilot, type SessionEvent, stateDirOf } from "./src/autopilot.ts"
import { COMMAND_TIMEOUT_MS } from "./src/config.ts"
import { inside } from "./src/dispatch.ts"

const exec = promisify(execFile)
const here = fileURLToPath(new URL(".", import.meta.url))
const live = new Map<string, () => void>()

const EVENTS = ["session.created", "session.step.started", "session.execution.started", "session.execution.succeeded", "session.execution.failed", "session.execution.interrupted"] as const

export default Plugin.define({
  id: `flocon.harness:${here}`,
  async setup(ctx) {
    const root = resolve(here, "..", "..", "..")
    if (root.split(sep).includes(".worktrees")) return
    live.get(root)?.()

    const isOurs = (dir: string | undefined) => dir !== undefined && (resolve(dir) === root || inside(root, dir))
    const sessionInfo = async (sessionID: string) =>
      (await ctx.session.get({ sessionID: sessionID as never })) as unknown as { agent?: string; parentID?: string; location?: { directory?: string } } | undefined

    /** Sessions located in this checkout or its worktrees: a server may serve other projects too. */
    const located = new Map<string, boolean>()
    const ours = async (sessionID: string): Promise<boolean> => {
      const known = located.get(sessionID)
      if (known !== undefined) return known
      try {
        const mine = isOurs((await sessionInfo(sessionID))?.location?.directory)
        if (located.size > 2000) located.clear()
        located.set(sessionID, mine)
        return mine
      } catch {
        return true // unknown: apply the policy rather than skip it
      }
    }

    const autopilot = new Autopilot({
      root,
      stateDir: stateDirOf(root),
      forgeApi: join(root, ".opencode", "bin", "forge-api"),
      serverStart: Math.round((Date.now() - process.uptime() * 1000) / 1000) * 1000,
      clock: Date.now,
      timer: { set: (fn, ms) => setTimeout(fn, ms), clear: (h) => clearTimeout(h as ReturnType<typeof setTimeout>) },
      pid: process.pid,
      alive: (pid) => {
        try {
          process.kill(pid, 0)
          return true
        } catch (error) {
          return (error as NodeJS.ErrnoException).code === "EPERM"
        }
      },
      run: async (cmd, args) => {
        try {
          return (await exec(cmd, args, { cwd: root, timeout: COMMAND_TIMEOUT_MS, maxBuffer: 16 << 20 })).stdout
        } catch {
          return undefined
        }
      },
      prompt: (sessionID, text) => ctx.session.prompt({ sessionID: sessionID as never, text } as never),
      switchAgent: (sessionID, agent) => ctx.session.switchAgent({ sessionID: sessionID as never, agent: agent as never } as never),
      describe: async (sessionID) => {
        const info = await sessionInfo(sessionID)
        return info?.agent && isOurs(info.location?.directory) ? { agent: info.agent, parentID: info.parentID } : undefined
      },
    })

    const controller = new AbortController()
    const registrations: { dispose(): Promise<void> }[] = []
    const report = (where: string) => (error: unknown) => void autopilot.log(`${where} failed: ${String(error)}`)
    const stop = () => {
      controller.abort()
      autopilot.dispose()
      for (const r of registrations) void r.dispose().catch(() => {})
      if (live.get(root) === stop) live.delete(root)
    }
    live.set(root, stop)
    await autopilot.load().catch(report("load"))

    registrations.push(
      await ctx.tool.hook("execute.before", async (event) => {
        if (!(await ours(event.sessionID))) return
        const reason = await autopilot.beforeTool({ tool: event.tool, agent: event.agent, sessionID: event.sessionID, input: event.input, callID: event.id })
        if (reason) throw new Error(`Flocon policy: ${reason}`)
      }),
      await ctx.tool.hook("execute.after", (event) => {
        autopilot.afterTool(event.id, event.tool, event.status === "completed")
      }),
    )

    type Input = Record<string, string | undefined>
    const tool = (name: string, description: string, run: (sessionID: string, agent: string, input: Input) => Promise<string> | string, properties: Record<string, string> = {}) => ({
      name,
      description,
      input: {
        type: "object",
        properties: Object.fromEntries(Object.entries(properties).map(([key, text]) => [key, { type: "string", description: text }])),
        required: Object.keys(properties),
        additionalProperties: false,
      },
      options: { codemode: false },
      execute: async (input: unknown, context: { sessionID: string; agent: string }) => {
        try {
          return { content: await run(context.sessionID, context.agent, (input ?? {}) as Input) }
        } catch (error) {
          return { content: `Failed: ${error instanceof Error ? error.message : String(error)}` }
        }
      },
    })
    const tools = [
      tool("flocon_claim", "Conductor only: hold the single conductor lease of this checkout and turn the autopilot on.", (s, a) => autopilot.claim(s, a)),
      tool("flocon_pause", "Turn the autopilot off. Running subagents finish; nothing new is sent.", () => autopilot.pause()),
      tool("flocon_status", "Read-only: lease, lanes with their models, pending items, and the open issues and PRs with what each waits on.", () => autopilot.status()),
      tool("flocon_human", "Read-only: what waits on the owner (questions, approvals, issues to release) and what came from strangers.", () => autopilot.human()),
      tool("flocon_read", "Read one issue or PR of this repository with its discussion. Text by people outside .forgejo/APPROVERS is left out.", (_s, _a, input) => autopilot.read(Number(input.number)), {
        number: "The issue or PR number, e.g. 12",
      }),
      tool("flocon_lane", "Conductor: the lane comment of a writer session, with the model the harness saw it use. Post it as is.", (_s, _a, input) => autopilot.laneComment(input.session ?? "", Number(input.attempt) || 1), {
        session: "The writer's session id (ses_...)",
        attempt: "The ATTEMPT number of the brief",
      }),
      tool("flocon_verdict", "Reviewer only: record PASS or FIX for the commit you were sent to review. For a whole-branch review of a committed, clean worktree.", (s, a, input) => autopilot.recordVerdict(s, a, input.verdict ?? ""), {
        verdict: "PASS or FIX",
      }),
    ]
    registrations.push(
      await ctx.tool.transform((editor) => {
        for (const t of tools) editor.add(t as never)
      }),
    )

    void (async () => {
      try {
        for await (const event of ctx.event.subscribe({ types: [...EVENTS], signal: controller.signal })) {
          const { type, data, location } = event as unknown as { type: string; data?: SessionEvent; location?: { directory?: string } }
          if (!data?.sessionID) continue
          if (type === "session.created" && !isOurs(location?.directory)) continue
          // Not awaited: one slow lookup must not stall the stream.
          void autopilot.onEvent(type, data).catch(report("event"))
        }
      } catch (error) {
        if (!controller.signal.aborted) report("event stream")(error)
      }
    })()

    autopilot.start()
    return async () => stop()
  },
})
