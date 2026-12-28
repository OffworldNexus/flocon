/** Reading shell commands well enough to judge them. Literal and conservative: what cannot be read is refused by callers. */

/** Keywords and wrappers that stand before the command that really runs, and a shell that runs a script. */
const PREFIX = /^(?:(?:do|then|else|elif|if|while|until|time|!|nohup|exec|command|builtin)\s+|(?:timeout|nice|ionice|env|sudo|stdbuf|setsid|xargs)\s+(?:-\S+\s+(?:\d+\s+)?)*(?:\d+\S*\s+)?|(?:\S*\/)?(?:ba|da|z|k)?sh\s+(?:-[a-bd-zA-Z]+\s+)*(?=[^\s-])|[A-Za-z_][A-Za-z0-9_]*=\S*\s+)/

const SHELL = "(?:\\S*\\/)?(?:ba|da|z|k)?sh"
/** A shell started with a command string: `bash -lc '…'`, `sh -c "…"`, `zsh -c …`. */
const SHELL_C = new RegExp(`(^|[\\s;&|(])${SHELL}(?:\\s+-[a-zA-Z]+)*?\\s+-[a-zA-Z]*c[a-zA-Z]*\\s+(?:'([^']*)'|"([^"]*)"|([^\\s'"]+))`, "g")
const SHELL_C_WORD = new RegExp(`(^|\\s)${SHELL}(?:\\s+-[a-zA-Z]+)*\\s+-[a-zA-Z]*c[a-zA-Z]*(\\s|$)`)

/**
 * A directory before `bin/heavy`: no quote, no metacharacter, no `#` (a comment) and no expansion, so the word is what it
 * looks like and starts where the regular expression says.
 */
const DIR = "[^\\s'\"`$\\\\;&|()<>#*?\\[\\]{}~]*\\/"
/**
 * A shell string that bin/heavy runs as its command (`bin/heavy bash -c '…'`). The string runs under the lock, so its
 * builds are bin/heavy's. Only a string the outer shell does not expand is matched: single quotes, or double quotes with
 * no `$`, backtick or backslash. `bin/heavy bash -c "$(cargo build)"` runs its build before bin/heavy starts. The words
 * before it hold no quote, so the quotes are paired as the shell pairs them (see closedBefore).
 */
const HEAVY_SHELL_C = new RegExp(
  `((?:^|[;&|(\\n])\\s*(?:(?:do|then|else|if|while|until|!)\\s+)*(?:${DIR})?bin\\/heavy\\s+(?:${DIR})?(?:ba|da|z|k)?sh(?:\\s+-[a-zA-Z]+)*?\\s+-[a-zA-Z]*c[a-zA-Z]*\\s+)(?:'[^']*'|"[^"$\`\\\\]*")`,
  "g",
)

/**
 * Whether the text before a match ends outside every quote, and holds nothing this reader cannot pair the way the shell
 * does: a substitution, an ANSI-C string, a backtick, a heredoc, a comment or a parameter expansion other than `${NAME}`
 * (its quotes nest). Then a quote that a regular expression takes for an opening one is one the shell takes for it too.
 * Otherwise `echo "; bin/heavy bash -c '" ; cargo build ; echo "'"` would hide the build: the shell runs it outside the lock.
 */
function closedBefore(text: string): boolean {
  // `${NAME}` is a plain variable; any other `${` (`${x:-"'"}`) holds quotes this reader cannot pair.
  if (/\$\(|\$'|`|<\(|>\(|<<|#|\$\{(?!\w+\})/.test(text)) return false
  let quote = ""
  for (let i = 0; i < text.length; i++) {
    const c = text.charAt(i)
    if (c === "\\" && quote !== "'") {
      i++
      continue
    }
    if (quote !== "") {
      if (c === quote) quote = ""
      continue
    }
    if (c === "'" || c === '"') quote = c
  }
  return quote === ""
}

/**
 * The command with each shell string that bin/heavy runs emptied. What is left is what runs outside the lock, and only that
 * is held to the heavy-command rule. The emptied string is still judged, by segments(), as every other one.
 */
export const outsideHeavy = (command: string): string =>
  command.replace(HEAVY_SHELL_C, (match: string, head: string, offset: number, whole: string) =>
    closedBefore(whole.slice(0, offset)) ? `${head}''` : match,
  )

/** Whether a simple command is a shell started with a command string that could not be read: such a string is refused. */
export const isShellC = (segment: string): boolean => SHELL_C_WORD.test(segment) && !inContainer(segment)

/**
 * A command run inside one of this machine's flocon-* containers, which is the container's business: its shell string is
 * not a host command, so it is neither unwrapped nor refused for a variable. The container is named by `docker exec`, and
 * only flocon-* containers can be exec'd into (docker in policy.ts).
 */
const CONTAINER_EXEC = /^(?:(?:if|then|else|elif|while|until|do|!)\s+)*(?:\S*\/)?docker\s+(?:-\S+\s+)*(?:container\s+)?exec\s+(?:-\S+\s+)*flocon-[\w.-]+(\s|$)/
export const inContainer = (simple: string): boolean => CONTAINER_EXEC.test(simple.trim())

const SEPARATOR = /\n|&&|\|\||;|\||&/

/**
 * Replaces a shell's command string by the command itself, so that it is judged like one typed in the line. A string with
 * a variable, a substitution or a backslash stays as it is, and `isShellC` refuses it: nothing can read it here.
 */
export function unwrapShellC(command: string): string {
  let out = command
  for (let round = 0; round < 5; round++) {
    const next = out.replace(
      SHELL_C,
      (match: string, lead: string, single: string | undefined, double: string | undefined, bare: string | undefined, offset: number, whole: string) => {
        const inner = single ?? double ?? bare ?? ""
        const simple = whole.slice(0, offset).split(SEPARATOR).at(-1) ?? ""
        if (inContainer(simple)) return match
        return /[$`\\]/.test(inner) ? match : `${lead}; ${inner}; `
      },
    )
    if (next === out) break
    out = next
  }
  return out
}

/** The simple commands of a shell line, without harmless redirections, grouping, wrappers and variable prefixes. */
export function segments(command: string): string[] {
  return unwrapShellC(command)
    .replace(/\s*\d?>>?\s*\/dev\/null/g, " ")
    .replace(/\s*&>>?\s*\/dev\/null/g, " ")
    .replace(/\s*\d?>&\d/g, " ")
    .split(/\n|&&|\|\||;|\||&/)
    .map((s) => {
      let out = s.trim().replace(/^[({]\s*/, "").replace(/\s*[)}]$/, "")
      for (let next = out.replace(PREFIX, ""); next !== out; next = out.replace(PREFIX, "")) out = next
      // `"gh" auth token` and `\gh auth token` run gh: quotes and backslashes in the program word name the same program.
      return out.trim().replace(/^\S+/, (word) => word.replace(/["'\\]/g, ""))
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
