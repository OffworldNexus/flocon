/**
 * Provider usage limits (these messages were observed verbatim):
 *
 *   You've hit your weekly limit · resets 11am (Europe/Madrid) · out of usage credits
 *   Resets at 12/8/2026, 11:00:00 AM GMT+1.
 *
 * A usage limit is not a failure to retry: nothing works until the reset, so the autopilot holds every delivery and
 * resumes once after it.
 */
export interface ExecutionError {
  type?: string
  message?: string
  status?: number
  response?: { body?: string }
  retryAfterMs?: number
}

export type Classified = { kind: "usage-limit"; resetAt: number; source: string } | { kind: "rate-limit"; retryAt: number } | { kind: "error" }

const USAGE = /hit your (?:\w+[- ])?limit|usage limit|out of usage credits|limit reached/i
/** When no reset time can be parsed from a usage-limit error, probe again after this long. */
export const UNKNOWN_RESET_MS = 60 * 60_000
const RATE_LIMIT_DEFAULT_MS = 5 * 60_000

export function classify(error: ExecutionError | undefined, now: number): Classified {
  const text = [error?.message, error?.response?.body].filter(Boolean).join("\n")
  if (USAGE.test(text)) {
    const parsed = parseReset(text, now)
    if (parsed) return { kind: "usage-limit", resetAt: parsed.at, source: parsed.source }
    if (error?.retryAfterMs) return { kind: "usage-limit", resetAt: now + error.retryAfterMs, source: "retryAfterMs" }
    return { kind: "usage-limit", resetAt: now + UNKNOWN_RESET_MS, source: "unknown (probe in 60 min)" }
  }
  if (error?.status === 429 || /rate.?limit|overloaded|too many requests/i.test(text)) {
    return { kind: "rate-limit", retryAt: now + (error?.retryAfterMs ?? RATE_LIMIT_DEFAULT_MS) }
  }
  return { kind: "error" }
}

/** Absolute form first ("Resets at 12/8/2026, 11:00:00 AM GMT+1"), then the relative one ("resets 11am (Europe/Madrid)"). */
export function parseReset(text: string, now: number): { at: number; source: string } | undefined {
  const abs = text.match(
    /resets? at (\d{1,2})\/(\d{1,2})\/(\d{4}),? (\d{1,2}):(\d{2})(?::(\d{2}))? ?(AM|PM)?\s*(?:GMT|UTC)?([+-]\d{1,2})?(?::?(\d{2}))?/i,
  )
  if (abs) {
    const [, mo, d, y, h, mi, s, ampm, offH, offM] = abs
    let hour = Number(h) % (ampm ? 12 : 24)
    if (ampm?.toUpperCase() === "PM") hour += 12
    const sign = offH?.startsWith("-") ? -1 : 1
    const offset = offH ? sign * (Math.abs(Number(offH)) * 60 + Number(offM ?? 0)) : 0
    const at = Date.UTC(Number(y), Number(mo) - 1, Number(d), hour, Number(mi), Number(s ?? 0)) - offset * 60_000
    if (Number.isFinite(at)) return { at, source: "absolute" }
  }
  const rel = text.match(/resets? (\d{1,2})(?::(\d{2}))? ?(am|pm)\s*\(([A-Za-z_]+\/[A-Za-z_/]+)\)/i)
  if (rel) {
    const [, h, mi, ampm, tz] = rel
    let hour = Number(h) % 12
    if (ampm?.toLowerCase() === "pm") hour += 12
    const at = tz ? nextWallClock(now, hour, Number(mi ?? 0), tz) : undefined
    if (at !== undefined) return { at, source: `relative (${tz})` }
  }
  return undefined
}

/** The next instant after `now` at which the wall clock in `tz` reads hour:minute. */
function nextWallClock(now: number, hour: number, minute: number, tz: string): number | undefined {
  try {
    for (let day = 0; day < 8; day++) {
      const probe = new Date(now + day * 86_400_000)
      const parts = Object.fromEntries(
        new Intl.DateTimeFormat("en-US", { timeZone: tz, year: "numeric", month: "2-digit", day: "2-digit" })
          .formatToParts(probe)
          .map((p) => [p.type, p.value]),
      )
      const guess = Date.UTC(Number(parts.year), Number(parts.month) - 1, Number(parts.day), hour, minute)
      const at = guess - offsetMinutes(guess, tz) * 60_000
      if (at > now) return at
    }
  } catch {
    return undefined
  }
  return undefined
}

function offsetMinutes(utc: number, tz: string): number {
  const parts = Object.fromEntries(
    new Intl.DateTimeFormat("en-US", {
      timeZone: tz,
      hourCycle: "h23",
      year: "numeric",
      month: "2-digit",
      day: "2-digit",
      hour: "2-digit",
      minute: "2-digit",
    })
      .formatToParts(new Date(utc))
      .map((p) => [p.type, p.value]),
  )
  const local = Date.UTC(Number(parts.year), Number(parts.month) - 1, Number(parts.day), Number(parts.hour), Number(parts.minute))
  return Math.round((local - utc) / 60_000)
}

