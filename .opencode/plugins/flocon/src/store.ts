/** Small JSON state files under `.opencode/state/` (gitignored), written atomically, and the autopilot log. */
import { appendFile, mkdir, readFile, rename, writeFile } from "node:fs/promises"
import { join } from "node:path"

export async function readJson(dir: string, name: string): Promise<unknown> {
  try {
    return JSON.parse(await readFile(join(dir, name), "utf8"))
  } catch {
    return undefined
  }
}

export async function writeJson(dir: string, name: string, value: unknown): Promise<void> {
  await mkdir(dir, { recursive: true })
  const target = join(dir, name)
  const temp = `${target}.${process.pid}.${Date.now()}.tmp`
  await writeFile(temp, `${JSON.stringify(value, null, 2)}\n`, "utf8")
  await rename(temp, target)
}

export async function appendLog(dir: string, now: number, line: string): Promise<void> {
  try {
    await mkdir(dir, { recursive: true })
    await appendFile(join(dir, "flocon.log"), `${new Date(now).toISOString()} ${line}\n`, "utf8")
  } catch {
    // Logging never breaks a decision.
  }
}
