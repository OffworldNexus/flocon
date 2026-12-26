/**
 * The prompts, commands, labels and docs agree with the code that enforces them: a role without an agent file, a model
 * that differs from the routing, a skill or agent that does not exist, a label the code uses and the forge does not have.
 *
 *   bun .opencode/plugins/flocon/src/lint.ts <repository root>
 */
import { existsSync, readdirSync, readFileSync } from "node:fs"
import { dirname, join, resolve } from "node:path"
import { CONDUCTOR, EXPERT, IMPLEMENTER, LABEL_HUMAN, LABEL_NEEDS_APPROVAL, LABELS, MODEL_OF, REVIEWER } from "./config.ts"
import { parseApprovers } from "./trust.ts"

const ROLES: Record<string, string> = { [CONDUCTOR]: "primary", [IMPLEMENTER]: "subagent", [REVIEWER]: "subagent", [EXPERT]: "subagent" }

function frontmatter(text: string): Record<string, string> {
  const block = /^---\n([\s\S]*?)\n---\n/.exec(text)?.[1] ?? ""
  const pairs = block.split("\n").map((line) => /^([a-z_]+):\s*(.*)$/.exec(line))
  return Object.fromEntries(pairs.flatMap((m) => (m ? [[m[1], (m[2] ?? "").replace(/^["']|["']$/g, "")]] : [])))
}

const read = (path: string) => (existsSync(path) ? readFileSync(path, "utf8") : "")
const list = (dir: string) => (existsSync(dir) ? readdirSync(dir, { recursive: true, encoding: "utf8" }) : [])

export function lint(root: string): string[] {
  const problems: string[] = []
  const oc = join(root, ".opencode")
  const agents = list(join(oc, "agents")).map((f) => f.replace(/\.md$/, ""))

  for (const [role, mode] of Object.entries(ROLES)) {
    if (!agents.includes(role)) problems.push(`agents/${role}.md is missing: the policy enforces that role`)
    else {
      const fm = frontmatter(read(join(oc, "agents", `${role}.md`)))
      if (!fm.description) problems.push(`agents/${role}.md: no description`)
      if (fm.mode !== mode) problems.push(`agents/${role}.md: mode must be ${mode}`)
      if (fm.model !== MODEL_OF[role]) problems.push(`agents/${role}.md: runs ${fm.model} but the routing says ${MODEL_OF[role]}`)
    }
  }
  for (const file of list(join(oc, "commands"))) {
    const fm = frontmatter(read(join(oc, "commands", file)))
    if (!fm.description) problems.push(`commands/${file}: no description`)
    if (fm.agent && !agents.includes(fm.agent)) problems.push(`commands/${file}: agent ${fm.agent} does not exist`)
  }
  for (const file of [...agents.map((a) => `agents/${a}.md`), ...list(join(oc, "commands")).map((f) => `commands/${f}`)]) {
    for (const m of read(join(oc, file)).matchAll(/skill `([a-z0-9-]+)`/g)) {
      const skill = frontmatter(read(join(oc, "skills", m[1] ?? "", "SKILL.md")))
      if (skill.name !== m[1] || !skill.description) problems.push(`${file}: skill ${m[1]} does not exist, or lacks its name or description`)
    }
  }

  const labels = read(join(oc, "labels.tsv")).trim().split("\n").slice(1).map((l) => l.split("\t"))
  for (const [name, color, description] of labels) {
    if (!name || !/^[0-9a-f]{6}$/.test(color ?? "") || !description) problems.push(`labels.tsv: "${name}" needs a name, a six-digit colour and a description`)
  }
  for (const label of [...Object.values(LABELS), LABEL_HUMAN, LABEL_NEEDS_APPROVAL]) {
    if (!labels.some(([name]) => name === label)) problems.push(`labels.tsv: ${label} is used by the code but not listed`)
  }
  if (parseApprovers(read(join(root, ".forgejo", "APPROVERS"))).length === 0) problems.push(".forgejo/APPROVERS lists nobody")

  const docs = ["AGENTS.md", ".opencode/skills/flocon-workflow/SKILL.md", ...list(join(root, "docs")).filter((f) => f.endsWith(".md")).map((f) => `docs/${f}`)]
  for (const doc of docs) {
    for (const m of read(join(root, doc)).matchAll(/\]\((?!https?:|#|mailto:)([^)#\s]+)(#[^)]*)?\)/g)) {
      if (!existsSync(resolve(dirname(join(root, doc)), m[1] ?? ""))) problems.push(`${doc}: broken link ${m[1]}`)
    }
  }
  return problems
}

if (import.meta.main) {
  const problems = lint(resolve(process.argv[2] ?? "."))
  for (const p of problems) console.error(`harness lint: ${p}`)
  if (problems.length) process.exit(1)
}
