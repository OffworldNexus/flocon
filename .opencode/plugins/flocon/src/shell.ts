/** Reading shell commands well enough to judge them. Literal and conservative: what cannot be read is refused by callers. */

/** Keywords and wrappers that stand before the command that really runs. */
const PREFIX = /^(?:(?:do|then|else|time|!|nohup|exec|command|builtin)\s+|(?:timeout|nice|ionice|env|sudo|stdbuf|setsid|xargs)\s+(?:-\S+\s+(?:\d+\s+)?)*(?:\d+\S*\s+)?|[A-Za-z_][A-Za-z0-9_]*=\S*\s+)/

/** The simple commands of a shell line, without harmless redirections, grouping, wrappers and variable prefixes. */
export function segments(command: string): string[] {
  return command
    .replace(/\s*\d?>>?\s*\/dev\/null/g, " ")
    .replace(/\s*&>>?\s*\/dev\/null/g, " ")
    .replace(/\s*\d?>&\d/g, " ")
    .split(/\n|&&|\|\||;|\||&/)
    .map((s) => {
      let out = s.trim().replace(/^[({]\s*/, "").replace(/\s*[)}]$/, "")
      for (let next = out.replace(PREFIX, ""); next !== out; next = out.replace(PREFIX, "")) out = next
      return out.trim()
    })
    .filter(Boolean)
}

/**
 * The words of one simple command, or undefined when the line is anything more: an operator, a redirection, an expansion
 * or an unclosed quote. `"$(cat <absolute path>)"` is the one expansion understood, as `{ cat: path }`: fj takes a new
 * issue body only as an argument.
 */
export type Word = string | { cat: string }
export function words(command: string): Word[] | undefined {
  const out: Word[] = []
  let rest = command.trim()
  while (rest !== "") {
    const cat = /^"\$\(cat (\/[\w./-]+)\)"(?=\s|$)/.exec(rest)
    if (cat) {
      out.push({ cat: cat[1] ?? "" })
      rest = rest.slice(cat[0].length).trimStart()
      continue
    }
    const word = /^(?:'[^']*'|"[^"$`\\]*"|[^\s'"$`\\;&|<>(){}*?[\]#~!]|(?<=[^\s])[#!~])+(?=\s|$)/.exec(rest)
    if (!word) return undefined
    out.push(word[0].replace(/'([^']*)'|"([^"]*)"/g, (_m, a?: string, b?: string) => a ?? b ?? ""))
    rest = rest.slice(word[0].length)
    // A newline between words is a second command.
    if (/^[^\S\n]*\n/.test(rest)) return undefined
    rest = rest.trimStart()
  }
  return out
}

export interface Git {
  dir?: string
  sub: string
  rest: string
}

export function parseGit(segment: string): Git | undefined {
  const m = /^git((?:\s+-C\s+\S+|\s+-c\s+\S+|\s+--no-pager)*)\s+([a-z][a-z-]*)\b\s*(.*)$/.exec(segment)
  if (!m) return undefined
  const dir = /-C\s+(\S+)/.exec(m[1] ?? "")?.[1]
  return { dir: dir?.replace(/^["']|["']$/g, ""), sub: m[2] ?? "", rest: (m[3] ?? "").trim() }
}

/** A path that only the shell can resolve: paths are compared literally, so it is refused rather than guessed. */
export const UNRESOLVED = /\$|`|^~/

/** A wait in command position, a watch flag, or a loop that polls. */
export function waits(command: string): boolean {
  if (/--watch\b|(\$\(|`)\s*(sleep|wait)\b|\buntil\b[^\n]*\bdo\b|\bwhile\s+(true|:|!|sleep|\[)[^\n]*\bdo\b/.test(command)) return true
  return segments(command).some((s) => /^(sleep|watch|wait|inotifywait)(\s|$)/.test(s))
}

const READ_ONLY: RegExp[] = [
  /^git(\s+--no-pager|\s+-C\s+\S+)*\s+(status|log|diff|show|rev-parse|rev-list|ls-files|ls-tree|blame|merge-base|cat-file|describe|shortlog|grep|fetch)\b(?!.*\s--output\b)/,
  /^git(\s+-C\s+\S+)?\s+remote(\s+-v)?$/,
  /^git(\s+-C\s+\S+)?\s+worktree\s+list\b/,
  /^git(\s+-C\s+\S+)?\s+branch(\s+(--list|-a|-r|-vv?|--show-current|--contains\s+\S+|--merged(\s+\S+)?))*$/,
  /^(ls|cat|head|tail|wc|grep|rg|stat|file|pwd|echo|printf|jq|cut|tr|diff|tree|test|true|false|date|basename|dirname|realpath|which|nl|column|sha256sum|df|free|nproc)(\s|$)/,
  /^sort\s(?!.*(-o|--output)\b)/,
  /^uniq(\s+-\S+)*(\s+\S+)?$/,
  /^find\s(?!.*\s-(delete|exec|execdir|ok|okdir|fprint|fprintf|fls)\b)/,
  /^(\S*\/)?bin\/check(\s+--harness)?$/,
  /^(\S*\/)?bin\/heavy\s+cargo\s+(test|nextest|clippy|check|build|doc|tree|metadata|deny|fmt\s+--all\s+--check)\b(?!.*--fix\b)/,
  /^bun\s+(test|run\s+(test|typecheck))(\s|$)/,
  /^bunx?\s+(x\s+)?tsc\s+--noEmit(\s|$)/,
  /^(\S*\/)?\.opencode\/bin\/forge-api\s/,
  /^fj\s/, // judged by forge-command.ts, which knows its reads from its writes
  /^cd\s+\S+$/,
]

/** Commands a reviewer or a conductor without the lease may run. */
export function isReadOnly(command: string): boolean {
  if (/\$\(|`|<\(|>\(/.test(command)) return false
  return segments(command).every((s) => !/(^|[^>&\d])>>?/.test(s) && READ_ONLY.some((r) => r.test(s)))
}
