/** The shell scripts, run for real against fake `curl`, `fj`, `df` and `free` on PATH and a throwaway HOME. */
import { describe, expect, test } from "bun:test"
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join, resolve } from "node:path"

const REPO = resolve(import.meta.dir, "..", "..", "..", "..")
const API = "/repos/OffworldNexus/flocon/pulls/1"
const SHA = "a".repeat(40)
const STALE = "stale-token"
const FRESH = "fresh-token"
const GIB = 1024 ** 3

function sandbox(commands: Record<string, string>) {
  const dir = mkdtempSync(join(tmpdir(), "flocon-scripts-"))
  const store = join(dir, ".local/share/forgejo-cli")
  mkdirSync(store, { recursive: true })
  mkdirSync(join(dir, "bin"))
  writeFileSync(join(store, "keys.json"), JSON.stringify({ hosts: { "forge.offworld.nexus": { token: STALE } } }))
  for (const [name, body] of Object.entries(commands)) {
    writeFileSync(join(dir, "bin", name), `#!/usr/bin/env bash\n${body}\n`)
    chmodSync(join(dir, "bin", name), 0o755)
  }
  const env = { PATH: `${join(dir, "bin")}:${process.env.PATH}`, HOME: dir }
  const start = (args: string[], extra: Record<string, string> = {}) => Bun.spawn(args, { cwd: dir, env: { ...env, ...extra }, stdout: "pipe", stderr: "pipe" })
  const run = async (args: string[], extra?: Record<string, string>) => {
    const p = start(args, extra)
    const [stdout, stderr] = await Promise.all([new Response(p.stdout).text(), new Response(p.stderr).text()])
    return { code: await p.exited, stdout, stderr }
  }
  const log = (name: string) => (existsSync(join(dir, name)) ? readFileSync(join(dir, name), "utf8").trim().split("\n") : [])
  return { dir, start, run, log }
}

/** curl accepts one token; fj renews the stored one, and prints it as a careless tool would. */
const forge = (accepted: string, reply = '{"ok":true}\\n200') =>
  sandbox({
    curl: `echo "$*" >> "$HOME/argv.log"
for a in "$@"; do case "$a" in @*) token=$(sed 's/^Authorization: token //' "\${a#@}");; esac; done
echo "$token" >> "$HOME/tokens.log"
if [ "$token" = "${accepted}" ]; then printf '${reply}'; else printf '{}\\n401'; fi`,
    fj: `echo "$*" >> "$HOME/fj.log"; echo '{"hosts":{"forge.offworld.nexus":{"token":"${FRESH}"}}}' > "$HOME/.local/share/forgejo-cli/keys.json"; echo ${FRESH}`,
  })
const forgeApi = join(REPO, ".opencode/bin/forge-api")

describe("forge-api", () => {
  test("renews an expired token once, retries once, and shows the token nowhere", async () => {
    const s = forge(FRESH)
    const { code, stdout, stderr } = await s.run(["bash", "-x", forgeApi, API])
    expect({ code, stdout }).toEqual({ code: 0, stdout: '{"ok":true}\n' })
    expect(s.log("tokens.log")).toEqual([STALE, FRESH])
    for (const token of [STALE, FRESH]) expect([stdout, stderr, ...s.log("argv.log")].join()).not.toContain(token)
  })

  test("a second 401 is an error, not a loop; a valid token needs no renewal", async () => {
    const refusedToken = forge("another")
    expect(await refusedToken.run([forgeApi, API])).toMatchObject({ code: 1, stdout: "" })
    expect(refusedToken.log("tokens.log")).toHaveLength(2)
    const valid = forge(STALE)
    expect((await valid.run([forgeApi, API])).code).toBe(0)
    expect(valid.log("fj.log")).toEqual([])
  })

  test("only GETs this repository or /user, and an HTTP error is a failure", async () => {
    const s = forge(STALE)
    for (const path of ["/repos/other/repo/issues", "/repos/OffworldNexus/flocon/../../admin", "/repos/OffworldNexus/flocon/%2e%2e/x", "/admin/users", "pulls", ""]) expect((await s.run([forgeApi, path])).code).toBe(2)
    expect(s.log("argv.log")).toEqual([])
    await s.run([forgeApi, API])
    expect(s.log("argv.log")[0]).toContain("-X GET")
    expect((await forge(STALE, "{}\\n404").run([forgeApi, API])).code).toBe(22)
  })

  test("a broken token store stops it before any request", async () => {
    const s = forge(STALE)
    writeFileSync(join(s.dir, ".local/share/forgejo-cli/keys.json"), "{}")
    expect((await s.run([forgeApi, API])).code).toBe(1)
    expect(s.log("argv.log")).toEqual([])
  })
})

describe("forge-merge", () => {
  const forgeMerge = join(REPO, ".opencode/bin/forge-merge")
  test("sends the head with the request, and reports a refusal", async () => {
    const s = forge(STALE, "\\n200")
    expect((await s.run([forgeMerge, "4", SHA])).code).toBe(0)
    expect(s.log("argv.log")[0]).toContain(`-X POST -H Content-Type: application/json --data-binary {"Do":"merge","head_commit_id":"${SHA}"}`)
    expect(s.log("argv.log")[0]).toContain("/repos/OffworldNexus/flocon/pulls/4/merge")
    expect((await forge(STALE, "{}\\n409").run([forgeMerge, "4", SHA])).code).toBe(1)
    expect((await s.run([forgeMerge, "4", "abc"])).code).toBe(2)
  })
})

describe("forge-milestone", () => {
  const forgeMilestone = join(REPO, ".opencode/bin/forge-milestone")
  const SET = '{"milestone":{"id":13}}\\n200'

  test("sets the milestone of an issue with one PATCH, and reports a refusal", async () => {
    const s = forge(STALE, SET)
    expect((await s.run([forgeMilestone, "12", "13"])).code).toBe(0)
    expect(s.log("argv.log")[0]).toContain('-X PATCH -H Content-Type: application/json --data-binary {"milestone":13}')
    expect(s.log("argv.log")[0]).toContain("/repos/OffworldNexus/flocon/issues/12")
    expect((await forge(STALE, "{}\\n404").run([forgeMilestone, "12", "13"])).code).toBe(1)
  })

  test("the forge must answer with the milestone asked for: a success without it is a failure", async () => {
    const other = await forge(STALE, '{"milestone":{"id":14}}\\n200').run([forgeMilestone, "12", "13"])
    expect(other.code).toBe(1)
    expect(other.stderr).toContain("milestone 13")
    expect((await forge(STALE, '{"milestone":null}\\n200').run([forgeMilestone, "12", "13"])).code).toBe(1)
    expect((await forge(STALE, '{"ok":true}\\n200').run([forgeMilestone, "12", "13"])).code).toBe(1)
  })

  test("takes exactly two positive numbers, before any request", async () => {
    const s = forge(STALE, "\\n200")
    for (const args of [["12"], ["x", "13"], ["0", "13"], ["12", "0"], ["12", "13", "14"], ["12", "13;rm"]]) expect((await s.run([forgeMilestone, ...args])).code).toBe(2)
    expect(s.log("argv.log")).toEqual([])
  })
})

describe("bin/heavy", () => {
  const heavy = join(REPO, "bin/heavy")
  const machine = (disk: number, memory: number) => sandbox({ df: `echo Avail; echo ${disk * GIB}`, free: `echo "  total used free shared buff available"; echo "Mem: 1 1 1 1 1 ${memory * GIB}"` })

  test("runs the command politely, with the shared target directory, and returns its exit code", async () => {
    const s = machine(50, 20)
    const { code, stdout } = await s.run([heavy, "bash", "-c", "nice; ionice; echo $CARGO_BUILD_JOBS $CARGO_TARGET_DIR; exit 7"])
    expect(code).toBe(7)
    expect(stdout).toBe(`19\nidle\n2 ${s.dir}/.cache/flocon/target\n`)
    expect((await s.run([heavy, "bash", "-c", "echo $CARGO_TARGET_DIR"], { CARGO_TARGET_DIR: join(s.dir, "mine") })).stdout).toBe(`${s.dir}/mine\n`)
  })

  test("refuses to start when disk or memory is short, and says which", async () => {
    for (const [disk, memory, why] of [[7, 20, "7 GiB free on the disk"], [50, 5, "5 GiB of memory"]] as const) {
      const { code, stdout, stderr } = await machine(disk, memory).run([heavy, "echo", "started"])
      expect({ code, stdout }).toEqual({ code: 75, stdout: "" })
      expect(stderr).toContain(why)
    }
  })

  test("runs one command at a time, and a heavy command may call another", async () => {
    const s = machine(50, 20)
    const first = s.start([heavy, "bash", "-c", "echo in; read -r _ < <(tail -f --pid=$$ gate); echo first >> order"], {})
    writeFileSync(join(s.dir, "gate"), "")
    await first.stdout.getReader().read() // the first one holds the lock now
    const second = s.start([heavy, "bash", "-c", "echo second >> order"])
    expect(new TextDecoder().decode((await second.stderr.getReader().read()).value)).toContain("another heavy command is running")
    writeFileSync(join(s.dir, "gate"), "go\n")
    expect([await first.exited, await second.exited]).toEqual([0, 0])
    expect(s.log("order")).toEqual(["first", "second"])
    expect((await s.run([heavy, heavy, "echo", "nested"])).stdout).toBe("nested\n")
  })
})
