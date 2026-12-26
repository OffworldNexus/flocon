/**
 * Which actionable items were already delivered to the conductor. An item is sent once when it appears. If it is still
 * actionable later (the conductor did not act), it is sent again after a growing delay, at most MAX_SENDS times, then
 * parked: shown by flocon_status, never sent again. Items that stop being actionable are forgotten.
 *
 * A send is recorded before the prompt goes out: a lost prompt is covered by the resend delay, never by a burst.
 *
 * An item marked `once` (a stall) is final for its key once a conductor turn that received it has succeeded
 * (`acknowledge`). Until then it is resent on the normal schedule, so a prompt that was rejected, or a turn that was cut
 * short by a restart, is not lost. Its key changes with the activity that ends the episode, so an acknowledged stall is
 * not prompted again for the same silence.
 */
import { MAX_SENDS, RESEND_AFTER_MS } from "./config.ts"
import type { Item } from "./work.ts"

export interface Entry {
  key: string
  summary: string
  firstSeen: number
  sends: number
  lastSent?: number
  /** Marked `once` by its item. */
  once?: boolean
  /** A conductor turn that received this `once` item succeeded: it is final for this key. */
  acked?: boolean
}

export class Ledger {
  private entries = new Map<string, Entry>()

  constructor(saved?: unknown) {
    if (!Array.isArray(saved)) return
    for (const e of saved) if (typeof e?.key === "string" && typeof e.sends === "number") this.entries.set(e.key, e as Entry)
  }

  /** Forget what is no longer actionable, learn new items, return the ones to send now. */
  due(items: readonly Item[], now: number): Item[] {
    const current = new Set(items.map((i) => i.key))
    for (const key of this.entries.keys()) if (!current.has(key)) this.entries.delete(key)
    const send: Item[] = []
    for (const item of items) {
      const e = this.entries.get(item.key) ?? { key: item.key, summary: item.summary, firstSeen: now, sends: 0 }
      e.summary = item.summary
      e.once = item.once === true
      this.entries.set(item.key, e)
      if (e.acked) continue
      if (e.sends === 0) send.push(item)
      else if (e.sends < MAX_SENDS && e.lastSent !== undefined && now - e.lastSent >= (RESEND_AFTER_MS[e.sends - 1] ?? Number.POSITIVE_INFINITY)) send.push(item)
    }
    return send
  }

  /** Milliseconds until the next resend becomes due, if any. */
  nextResendIn(now: number): number | undefined {
    let next: number | undefined
    for (const e of this.entries.values()) {
      if (e.acked || e.sends === 0 || e.sends >= MAX_SENDS || e.lastSent === undefined) continue
      const at = e.lastSent + (RESEND_AFTER_MS[e.sends - 1] ?? Number.POSITIVE_INFINITY)
      if (Number.isFinite(at)) next = Math.min(next ?? Number.POSITIVE_INFINITY, Math.max(0, at - now))
    }
    return next
  }

  markSent(keys: readonly string[], now: number): void {
    for (const key of keys) {
      const e = this.entries.get(key)
      if (e) {
        e.sends += 1
        e.lastSent = now
      }
    }
  }

  /** A conductor turn that received these items succeeded. Only `once` items become final; the rest keep their schedule. */
  acknowledge(keys: readonly string[]): void {
    for (const key of keys) {
      const e = this.entries.get(key)
      if (e?.once) e.acked = true
    }
  }

  parked(): Entry[] {
    return [...this.entries.values()].filter((e) => e.sends >= MAX_SENDS)
  }

  list(): Entry[] {
    return [...this.entries.values()]
  }
}
