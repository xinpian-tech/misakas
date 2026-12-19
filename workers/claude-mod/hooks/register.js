// One worker-owned session. Match only prompts we submitted and their top-level turns.
let socketPath, queued, current, polling = false

async function exchange($, event) {
  const res = await $.http.fetch("http://localhost/bridge", {
    socketPath, method: "POST", redirect: "manual", timeoutMs: 2000,
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ ...event, session: await $.session.id() })
  })
  if (!res.ok) throw Error("Misakas bridge unavailable")
  return res.text ? JSON.parse(res.text) : null
}

// A steer can wait behind a long tool call. Keep polling for cancellation
// until Claude accepts it or the owning turn ends.
async function steer($, tag, cmd) {
  const result = await $.prompt.submit({ text: "[Misakas steer]\n" + cmd.text, wait: false })
  if (current === tag) {
    await exchange($, { ...tag, kind: result.drop ? "failure" : "ack", seq: cmd.seq })
  }
}

async function tick($) {
  if (polling || queued) return
  polling = true
  try {
    const state = (await $.session.info()).state?.status
    const ready = !current && state === "idle"
    const cmd = await exchange($, { kind: "poll", ready, state, ...current })
    if (!cmd) return
    if (cmd.kind === "run" && ready && !current) {
      queued = cmd.ticket
      const result = await $.prompt.submit({ text: "[Misakas " + cmd.ticket + "]\n" + cmd.prompt })
      if (result.drop) await exchange($, { kind: "failure", ticket: cmd.ticket })
    } else if (current && current.ticket === cmd.ticket && current.turn === cmd.turn) {
      const tag = current
      if (cmd.kind === "cancel") {
        await $.turn.abort({ turnId: tag.turn })
      } else if (cmd.kind === "steer") {
        void steer($, tag, cmd).catch(() => {
          if (current === tag) void exchange($, { ...tag, kind: "failure" }).catch(() => {})
        })
      }
    }
  } catch {
    // The worker bounds missed polls and deliveries. Never replay a prompt.
  } finally {
    polling = false
  }
}

export function register(on) {
  on("session.start", async ($, e, next) => {
    socketPath = await $.env.get("MISAKAS_PTY_SOCKET")
    if (socketPath && e.isInteractive) {
      await exchange($, { kind: "hello", interactive: e.isInteractive })
      $.clock.every(200, () => { void tick($) })
    }
    return next(e)
  })
  on("turn.start", async ($, e, next) => {
    if (e.agentId === undefined && queued && e.text.includes("[Misakas " + queued + "]\n")) {
      current = { ticket: queued, turn: e.turnId }
      queued = undefined
      await exchange($, { kind: "start", ...current })
    }
    return next(e)
  })
  on("tool.call", async ($, e, next) => {
    if (e.agentId !== undefined || !current) return next(e)
    const event = { ...current, kind: "tool", name: e.tool, id: e.tool_use_id }
    await exchange($, { ...event, status: "running" })
    const r = await next(e)
    await exchange($, { ...event, status: r.deny || r.isError ? "error" : "done" })
    return r
  })
  on("turn.complete", async ($, e, next) => {
    if (e.agentId === undefined && current && e.turnId === current.turn) {
      const tag = current
      current = undefined
      await exchange($, { ...tag, kind: "end", reason: e.reason, answer: e.answer })
    }
    return next(e)
  })
}
