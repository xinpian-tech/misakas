import { navigate } from "./motion.js";
type Message = {
  order: number;
  turn: string;
  role: "user" | "assistant" | "error" | "image";
  id?: string;
  text: string;
};
type Activity = {
  order: number;
  id: string;
  turn: string;
  title: string;
  input: string;
  output: string;
  status: string;
};
type View = {
  context: { used_tokens: number; window_tokens: number | null } | null;
  limits: {
    used_percent: number;
    minutes: number | null;
    resets_at: number | null;
  }[];
  provider: string;
  status: "connecting" | "ready" | "working" | "offline";
  model: string;
  models: { id: string; name: string }[];
  messages: Message[];
  activities: Activity[];
  turn_started_at: Record<string, number>;
  error: string | null;
};
type Summary = { id: number; title: string; preview: string };
const el = <T extends HTMLElement = HTMLElement>(id: string) =>
  document.getElementById(id) as T;
const draft = el<HTMLTextAreaElement>("draft"),
  models = el<HTMLDialogElement>("models"),
  page = el("page");
let sessions: Summary[] = [],
  session = 0,
  stream: EventSource | null = null,
  view: View | null = null,
  selected: string | null = null;
let clientErrors: Message[] = [],
  disconnected = false,
  submitting = false;
const revision = el<HTMLTextAreaElement>("revision");
let editTurn: string | null = null;
let waiting: { text: string; previous: string[] } | null = null;
let currentTurn = "";
let toolSession = 0;
const promptBox = el("prompt"),
  editPromptButton = el<HTMLButtonElement>("editPromptButton");
// Measure the resting layout, independent of the card's transition transform.
const promptSize = new ResizeObserver(() => {
  const prompt = promptBox.hidden ? el("editPrompt") : promptBox;
  el("historyDeck").style.setProperty(
    "--prompt-center",
    prompt.offsetTop + prompt.offsetHeight / 2 + "px",
  );
});
for (const node of [
  promptBox,
  el("editPrompt"),
  el("messages"),
  el("page"),
  document.querySelector<HTMLElement>("#page .card-link")!,
])
  promptSize.observe(node, { box: "border-box" });
let turns: string[] = [],
  sidebarKey = "",
  pagerKey = "";
function newButton(label: string, action: () => void) {
  const b = document.createElement("button");
  b.textContent = label;
  b.onclick = action;
  return b;
}
declare function markdownit(options: { html: boolean; linkify: boolean }): {
  render(source: string): string;
};
const markdown = markdownit({ html: false, linkify: true });
const bubbleSource = new WeakMap<Element, string>();
function generatedImageUrl(item: string) {
  return (
    "/api/generated-image?" +
    new URLSearchParams({ session: String(session), item })
  );
}
function generatedItemForPath(href: string) {
  if (!href.startsWith("/")) return;
  try {
    const path = decodeURIComponent(href);
    return view?.activities.find(
      (a) => a.title === "Generate image" && a.output === path,
    )?.id;
  } catch {
    return;
  }
}
function renderMarkdown(node: Element, source: string) {
  if (bubbleSource.get(node) === source) return;
  const template = document.createElement("template");
  template.innerHTML = markdown.render(source);
  for (const link of Array.from(
    template.content.querySelectorAll<HTMLAnchorElement>("a[href]"),
  )) {
    const href = link.getAttribute("href")!;
    const item = generatedItemForPath(href);
    if (item) {
      link.href = generatedImageUrl(item);
      link.target = "_blank";
      link.rel = "noopener noreferrer";
      continue;
    }
    let url: URL;
    try {
      url = new URL(href, document.baseURI);
    } catch {
      continue;
    }
    if (
      link.parentElement?.tagName === "P" &&
      link.parentElement.textContent?.trim() === link.textContent?.trim() &&
      link.childNodes.length === 1 &&
      link.firstChild?.nodeType === Node.TEXT_NODE &&
      /\.(png|jpe?g|gif|webp|avif|svg)$/i.test(url.pathname) &&
      ["http:", "https:"].includes(url.protocol)
    ) {
      const img = document.createElement("img");
      img.alt = link.textContent || "Image";
      img.setAttribute("src", href);
      link.replaceChildren(img);
    }
    if (
      ["http:", "https:"].includes(url.protocol) &&
      url.origin !== location.origin
    ) {
      link.target = "_blank";
      link.rel = "noopener noreferrer";
    }
  }
  for (const img of Array.from(
    template.content.querySelectorAll<HTMLImageElement>("img[src]"),
  )) {
    const src = img.getAttribute("src")!;
    const item = generatedItemForPath(src);
    if (item) {
      img.src = generatedImageUrl(item);
      continue;
    }
    if (!/^(?:[a-z][a-z0-9+.-]*:|\/\/)/i.test(src)) {
      try {
        const path = decodeURIComponent(src.split(/[?#]/)[0]);
        img.src = "/api/images?" + new URLSearchParams({ path });
        const link = img.closest("a");
        if (link?.getAttribute("href") === src) link.href = img.src;
      } catch {
        /* Keep malformed URLs as written. */
      }
    }
  }
  node.replaceChildren(template.content);
  bubbleSource.set(node, source);
}
function bubble(msg: Message) {
  const node = document.createElement(msg.role === "assistant" ? "div" : "p");
  node.className = "bubble " + msg.role;
  if (msg.id) node.dataset.item = msg.id;
  node.setAttribute("aria-label", msg.role);
  fillBubble(node, msg);
  return node;
}
function fillBubble(node: Element, msg: Message) {
  if (msg.role === "image" && msg.id) {
    const img = document.createElement("img");
    img.alt = msg.text;
    img.src = generatedImageUrl(msg.id);
    node.replaceChildren(img);
    return;
  }
  if (msg.role === "assistant") renderMarkdown(node, msg.text);
  else node.textContent = msg.text;
  bubbleSource.set(node, msg.text);
}
function showError(text: string) {
  clientErrors.push({
    order: Number.MAX_SAFE_INTEGER,
    turn: selected ?? view?.messages.at(-1)?.turn ?? "",
    role: "error",
    text,
  });
  render();
}
function preference(key: string) {
  return "misakas." + session + "." + key;
}
function chosenModel() {
  return localStorage.getItem(preference("model")) || view?.model || "";
}
function renderSessions() {
  const rows = sessions.map((s) => ({ ...s }));
  const active = rows.find((row) => row.id === session);
  if (active && view?.messages.length) {
    active.title =
      view.messages.find((m) => m.role === "user")?.text.slice(0, 80) ||
      active.title;
    active.preview = view.messages.at(-1)!.text.slice(0, 160);
  }
  const key = JSON.stringify([session, rows]);
  if (key === sidebarKey) return;
  sidebarKey = key;
  el("title").textContent = active?.title || "New chat";
  el("sessions").replaceChildren(
    ...rows.map((row) => {
      const b = newButton("", () => selectChat(row.id));
      b.className = "session";
      b.setAttribute("aria-current", String(row.id === session));
      const text = document.createElement("div"),
        title = document.createElement("strong"),
        preview = document.createElement("small");
      title.textContent = row.title;
      preview.textContent = row.preview;
      text.append(title, preview);
      b.append(text);
      return b;
    }),
  );
}
function renderPager(current: string) {
  const key = JSON.stringify([turns, current]);
  if (key === pagerKey) return;
  pagerKey = key;
  el("pager").hidden = !turns.length;
  const active = turns.indexOf(current);
  const dots = el("turnDots");
  const buttons: HTMLButtonElement[] = [];
  for (
    let i = Math.max(0, active - 4);
    i <= Math.min(turns.length - 1, active + 4);
    i++
  ) {
    const d = i - active,
      b = newButton("", () => goTo(i));
    b.className = "turn-dot";
    b.setAttribute("aria-current", String(d === 0));
    b.title = `Turn ${i + 1} of ${turns.length}`;
    b.setAttribute("aria-label", b.title);
    b.style.setProperty("--offset", String(d));
    b.style.setProperty("--strength", String(1 - Math.abs(d) * 0.18));
    buttons.push(b);
  }
  dots.replaceChildren(...buttons);
}

const previewCache = new WeakMap<HTMLElement, string>();
function renderPreview(
  button: HTMLButtonElement,
  slot: HTMLElement,
  index: number,
  msgs: Message[],
) {
  const id = turns[index];
  slot.hidden = button.hidden = id === undefined;
  slot.dataset.turn = id ?? "";
  if (id === undefined) return;
  button.title = `Open turn ${index + 1}`;
  button.setAttribute("aria-label", button.title);
  const contents = msgs.filter((m) => m.turn === id),
    key = JSON.stringify([session, contents]);
  if (previewCache.get(button) === key) return;
  previewCache.set(button, key);
  const cards = document.createElement("div"),
    reply = document.createElement("div"),
    link = document.createElement("div"),
    prompt = document.createElement("div");
  cards.className = "turn-cards preview-cards";
  cards.inert = true;
  cards.setAttribute("aria-hidden", "true");
  reply.className = "response-stack";
  reply.append(...contents.filter((m) => m.role !== "user").map(bubble));
  link.className = "card-link";
  prompt.className = "turn-prompt";
  prompt.classList.add("markdown");
  renderMarkdown(prompt, contents.find((m) => m.role === "user")?.text || "");
  cards.append(reply, link, prompt);
  slot.replaceChildren(cards);
}
const previousPreview = el<HTMLButtonElement>("prevPreview"),
  nextPreview = el<HTMLButtonElement>("nextPreview");
previousPreview.onclick = () => goTo(turns.indexOf(currentTurn) - 1);
nextPreview.onclick = () => goTo(turns.indexOf(currentTurn) + 1);
function goTo(i: number) {
  if (i < 0 || i >= turns.length) return;
  if (submitting) return;
  const id = turns[i],
    owner = session;
  void navigate(() => {
    if (
      session !== owner ||
      id === currentTurn ||
      !turns.includes(id) ||
      submitting
    )
      return null;
    return {
      direction: turns.indexOf(id) > turns.indexOf(currentTurn) ? 1 : -1,
      apply: () => {
        editTurn = null;
        selected = id;
        el("messages").scrollTop = 0;
        render();
      },
    };
  });
}
const sendButton = el<HTMLButtonElement>("sendPrompt");
function ready() {
  return !submitting && !waiting && !disconnected && view?.status === "ready";
}
function sizeInput() {
  draft.style.height = "auto";
  draft.style.height = draft.scrollHeight + "px";
}
sendButton.onclick = () => submitPrompt();
el("saveEdit").onclick = () => submitPrompt(true);
el("cancelEdit").onclick = () => {
  editTurn = null;
  render();
  editPromptButton.focus();
};
function showTool(id: string) {
  const detail = Array.from(
    el("tools").querySelectorAll<HTMLDetailsElement>("details"),
  ).find((d) => d.dataset.id === id);
  if (detail) {
    detail.open = true;
    detail.scrollIntoView({ block: "nearest" });
  }
}
const tokens = new Intl.NumberFormat(undefined, {
  notation: "compact",
  maximumFractionDigits: 1,
});
function renderUsage() {
  const context = view?.context,
    ctx = el("contextUsage");
  ctx.textContent = context
    ? "Context " +
      tokens.format(context.used_tokens) +
      (context.window_tokens
        ? " / " + tokens.format(context.window_tokens)
        : "") +
      " tokens"
    : "Context —";
  ctx.title = context
    ? `${context.used_tokens.toLocaleString()} tokens used` +
      (context.window_tokens
        ? ` of ${context.window_tokens.toLocaleString()}`
        : "")
    : "Waiting for context usage from the agent";
  const limits = view?.limits ?? [],
    limit = el("limitUsage");
  const labels = limits.map((w, i) => {
    const m = w.minutes;
    const period =
      m == null
        ? "Limit " + (i + 1)
        : m % 1440 === 0
          ? m / 1440 + "d"
          : m % 60 === 0
            ? m / 60 + "h"
            : m + "m";
    return period + " " + Math.max(0, 100 - w.used_percent) + "% left";
  });
  limit.textContent = labels.length ? labels.join(" · ") : "Limits —";
  limit.title = labels.length
    ? labels
        .map(
          (label, i) =>
            label +
            (limits[i].resets_at
              ? " · resets " +
                new Date(limits[i].resets_at! * 1000).toLocaleString()
              : ""),
        )
        .join("\n")
    : "Account limits unavailable";
}
function render() {
  const msgs = [...(view?.messages || []), ...clientErrors];
  if (
    view?.error &&
    !msgs.some((m) => m.text === view?.error && m.role === "error")
  )
    msgs.push({
      order: Number.MAX_SAFE_INTEGER,
      turn: msgs.at(-1)?.turn || "",
      role: "error",
      text: view.error,
    });
  turns = [
    ...new Set([
      ...msgs.map((m) => m.turn),
      ...(view?.activities || []).map((a) => a.turn),
    ]),
  ];
  if (
    waiting &&
    msgs.some(
      (m) =>
        m.role === "user" &&
        !waiting!.previous.includes(m.turn) &&
        m.text.trim() === waiting!.text.trim(),
    )
  )
    waiting = null;
  if (waiting) turns.push("pending");
  const current =
    selected && turns.includes(selected) ? selected : turns.at(-1) || "";
  currentTurn = current;
  const userMessage = msgs.find((m) => m.role === "user" && m.turn === current);
  const display = current === "pending" ? waiting?.text : userMessage?.text;
  promptBox.hidden = display === undefined || editTurn === current;
  if (display !== undefined) renderMarkdown(el("promptContent"), display);
  editPromptButton.disabled = !ready();
  el("editPrompt").hidden = !editTurn || editTurn !== current;
  el<HTMLButtonElement>("saveEdit").disabled =
    !ready() || !revision.value.trim();
  sendButton.disabled = !ready() || !draft.value.trim();
  const last = view?.activities.filter((a) => a.turn === turns.at(-1)).at(-1);
  const log = el("messages"),
    deck = el("historyDeck"),
    index = turns.indexOf(current);
  const nearBottom = log.scrollHeight - log.scrollTop - log.clientHeight < 70;
  const entries = msgs.filter((m) => m.turn === current && m.role !== "user");
  el("page").parentElement!.dataset.turn = current;
  deck.hidden = index < 0;
  deck.classList.toggle("has-previous", index > 0);
  deck.classList.toggle("has-next", index >= 0 && index < turns.length - 1);
  log.classList.toggle(
    "awaiting",
    entries.length === 0 &&
      (current === "pending" ||
        (view?.status === "working" && index === turns.length - 1)),
  );
  while (log.children.length > entries.length) log.lastElementChild!.remove();
  entries.forEach((entry, i) => {
    const old = log.children[i];
    if (
      old &&
      old.className === "bubble " + entry.role &&
      (old.getAttribute("data-item") ?? null) === (entry.id ?? null)
    ) {
      if (entry.role !== "image" && bubbleSource.get(old) !== entry.text)
        fillBubble(old, entry);
      return;
    }
    const node = bubble(entry);
    if (old) old.replaceWith(node);
    else log.append(node);
  });
  if (nearBottom && selected === null) log.scrollTop = log.scrollHeight;
  renderPreview(previousPreview, el("previousCards"), index - 1, msgs);
  renderPreview(nextPreview, el("nextCards"), index + 1, msgs);
  const status = disconnected
    ? "Reconnecting…"
    : {
        connecting: "Connecting…",
        ready: "Ready",
        working: "Thinking…",
        offline: "Offline",
      }[view?.status || "connecting"];
  el("status").textContent =
    !disconnected && view?.status === "working" && last
      ? status + " · " + last.title + " · " + activityStatus(last.status)
      : status;
  el("activityButton").title =
    (view?.provider || "Codex") + " · " + status + " · View latest tool call";
  el("statusLine").classList.toggle(
    "working",
    !disconnected && view?.status === "working",
  );
  el<HTMLButtonElement>("activityButton").disabled = !view?.activities.length;
  el("modelButton").title = "Switch model · " + (chosenModel() || status);
  renderUsage();
  renderPager(current);
  renderSessions();
  renderToolLog();
}
const localTime = new Intl.DateTimeFormat(undefined, {
  hour: "2-digit",
  minute: "2-digit",
});
function renderToolLog() {
  const tools = el("tools");
  if (toolSession !== session) {
    tools.replaceChildren();
    tools.scrollTop = 0;
    toolSession = session;
  }
  const groups = new Map(
    Array.from(tools.querySelectorAll<HTMLElement>(".tool-group")).map((g) => [
      g.dataset.turn!,
      g,
    ]),
  );
  const rows = new Map(
    Array.from(tools.querySelectorAll<HTMLDetailsElement>("details")).map(
      (d) => [d.dataset.id!, d],
    ),
  );
  const all = view?.activities ?? [];
  if (!turns.length) {
    if (!tools.querySelector(".empty-tools")) {
      const empty = document.createElement("p");
      empty.className = "empty-tools";
      empty.textContent = "No turns yet.";
      tools.replaceChildren(empty);
    }
    return;
  }
  tools.querySelector(".empty-tools")?.remove();
  const orderedTurns = new Set(turns);
  for (const [id, group] of groups) {
    if (!orderedTurns.has(id)) group.remove();
  }
  for (const [index, id] of turns.entries()) {
    let group = groups.get(id);
    if (!group) {
      group = document.createElement("section");
      group.className = "tool-group";
      group.dataset.turn = id;
      const heading = document.createElement("h3");
      const button = newButton("", () => goTo(turns.indexOf(id)));
      button.className = "tool-divider";
      button.append(
        document.createElement("span"),
        document.createElement("time"),
      );
      heading.append(button);
      group.append(heading);
      groups.set(id, group);
    }
    if (tools.children[index] !== group)
      tools.insertBefore(group, tools.children[index] ?? null);
    const button = group.querySelector("button")!;
    if (id === currentTurn) button.setAttribute("aria-current", "page");
    else button.removeAttribute("aria-current");
    const label = button.querySelector("span")!;
    const number = "Turn " + (index + 1);
    if (label.textContent !== number) label.textContent = number;
    const time = button.querySelector("time")!;
    const stamp = view?.turn_started_at[id];
    time.hidden = stamp === undefined;
    if (stamp !== undefined) {
      const date = new Date(stamp * 1000);
      if (time.dateTime !== date.toISOString()) {
        time.dateTime = date.toISOString();
        time.textContent = localTime.format(date);
        time.title = date.toLocaleString();
      }
    }
  }
  for (const a of all) {
    const group = groups.get(a.turn)!;
    let box = rows.get(a.id);
    if (!box) {
      box = document.createElement("details");
      box.className = "tool";
      box.dataset.id = a.id;
      const summary = document.createElement("summary");
      summary.append(
        document.createElement("span"),
        document.createElement("small"),
      );
      box.append(summary);
      for (const label of ["Input", "Output"]) {
        const section = document.createElement("section"),
          heading = document.createElement("h3");
        section.className = "tool-" + label.toLowerCase();
        heading.textContent = label;
        section.append(heading, document.createElement("pre"));
        box.append(section);
      }
      group.append(box);
    }
    for (const [selector, value] of [
      ["summary span", a.title],
      ["summary small", activityStatus(a.status)],
      [".tool-input pre", a.input || "None"],
      [
        ".tool-output pre",
        a.output || (a.status === "inProgress" ? "Running…" : "None"),
      ],
    ]) {
      const field = box.querySelector(selector)!;
      if (field.textContent !== value) field.textContent = value;
    }
    rows.delete(a.id);
  }
  for (const unused of rows.values()) unused.remove();
}
function activityStatus(s: string) {
  return (
    (
      {
        inProgress: "Running",
        completed: "Completed",
        failed: "Failed",
        declined: "Declined",
      } as Record<string, string>
    )[s] || s
  );
}
async function loadSessions() {
  const r = await fetch("/api/sessions");
  if (!r.ok) throw Error(await r.text());
  sessions = await r.json();
  renderSessions();
}
function selectChat(id: number) {
  document.body.classList.remove("history");
  void navigate(() =>
    id === session
      ? null
      : {
          direction:
            sessions.findIndex((s) => s.id === id) >
            sessions.findIndex((s) => s.id === session)
              ? 1
              : -1,
          apply: () => openChat(id),
        },
  );
}
function openChat(id: number) {
  document.body.classList.remove("history");

  if (id === session && stream) return;

  stream?.close();
  session = id;
  localStorage.setItem("misakas.session", String(id));
  draft.value = sessionStorage.getItem(preference("draft")) || "";
  sizeInput();
  editTurn = null;
  waiting = null;
  view = null;
  selected = null;
  submitting = false;
  clientErrors = [];
  disconnected = false;
  render();
  const source = new EventSource("/api/events?session=" + id);
  stream = source;
  source.onmessage = ({ data }) => {
    if (stream !== source) return;
    view = JSON.parse(data);
    disconnected = false;
    render();
  };
  source.onerror = () => {
    if (stream === source) {
      disconnected = true;
      render();
    }
  };
}
el("newChat").onclick = async () => {
  try {
    const r = await fetch("/api/sessions", { method: "POST" });
    if (!r.ok) throw Error(await r.text());
    const row: Summary = await r.json();
    sessions.unshift(row);
    selectChat(row.id);
  } catch (e) {
    showError(String(e));
  }
};
el("showChats").onclick = () => document.body.classList.add("history");
el("activityButton").onclick = () => {
  const latest = view?.activities.at(-1);
  if (latest) showTool(latest.id);
};
el("modelButton").onclick = () => {
  const options = el("options");
  options.replaceChildren();
  for (const m of view?.models || []) {
    const b = newButton(m.name, () => {
      localStorage.setItem(preference("model"), m.id);
      models.close();
      render();
    });
    b.setAttribute("aria-pressed", String(m.id === chosenModel()));
    options.append(b);
  }
  if (!options.childElementCount)
    options.textContent =
      "Models are unavailable while the adapter is connecting.";
  models.showModal();
};
el("closeModels").onclick = () => models.close();
function submitPrompt(isRevision = false) {
  const id = session,
    turn = isRevision ? editTurn : null,
    text = (isRevision ? revision : draft).value;
  if (!ready() || !text.trim() || (isRevision && !turn)) return;
  if (turn && text === bubbleSource.get(el("promptContent"))) {
    editTurn = null;
    render();
    return;
  }
  void navigate(() => {
    if (id !== session || !ready()) return null;
    return {
      direction: 1,
      promptOrigin: turn ? undefined : draft,
      apply: () => {
        void send(id, text, turn);
      },
    };
  });
}
async function send(id: number, text: string, turn: string | null) {
  submitting = true;
  editTurn = null;
  selected = null;
  waiting = { text, previous: [...turns] };
  if (!turn) {
    draft.value = "";
    sessionStorage.removeItem(preference("draft"));
    sizeInput();
  }
  el("messages").scrollTop = 0;
  render();
  try {
    const r = await fetch("/api/messages?session=" + id, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        text,
        model: chosenModel() || null,
        edit_turn: turn,
      }),
    });
    if (!r.ok) throw Error(await r.text());
    const destination = Number(r.headers.get("x-session-id")) || id;
    if (id === session && destination !== id) {
      openChat(destination);
      waiting = { text, previous: [] };
      render();
      void loadSessions().catch(() => {});
    }
  } catch (e) {
    if (id === session) {
      waiting = null;
      selected = turn;
      editTurn = turn;
      if (turn) {
        revision.value = text;
      } else if (!draft.value) {
        draft.value = text;
        sessionStorage.setItem(preference("draft"), text);
        sizeInput();
      }
      showError(e instanceof Error ? e.message : String(e));
    } else if (!turn && !sessionStorage.getItem("misakas." + id + ".draft")) {
      sessionStorage.setItem("misakas." + id + ".draft", text);
    }
  } finally {
    if (id === session) {
      submitting = false;
      render();
    }
  }
}
promptBox.onclick = (event) => {
  if (event.target instanceof Element && event.target.closest("a")) return;
  if (!ready()) return;
  editTurn = currentTurn;
  revision.value = bubbleSource.get(el("promptContent")) || "";
  render();
  revision.focus();
};
revision.oninput = () => {
  el<HTMLButtonElement>("saveEdit").disabled =
    !ready() || !revision.value.trim();
};
revision.onkeydown = (e) => {
  if (e.key === "Escape") {
    editTurn = null;
    render();
    editPromptButton.focus();
  }
  if (e.key === "Enter" && e.ctrlKey && !e.isComposing) {
    e.preventDefault();
    submitPrompt(true);
  }
};
const settings = el<HTMLDialogElement>("settings"),
  size = el<HTMLSelectElement>("textSize");
size.value = localStorage.getItem("misakas.textSize") || "16";
function applySize() {
  document.documentElement.style.setProperty(
    "--response-size",
    size.value + "px",
  );
}
applySize();
size.onchange = () => {
  localStorage.setItem("misakas.textSize", size.value);
  applySize();
};
el("settingsButton").onclick = () => settings.showModal();
el("closeSettings").onclick = () => settings.close();
draft.onkeydown = (e) => {
  if (e.ctrlKey && e.key === "Enter" && !e.isComposing) {
    e.preventDefault();
    submitPrompt();
  }
};
draft.oninput = () => {
  sizeInput();
  sendButton.disabled = !ready() || !draft.value.trim();
  sessionStorage.setItem(preference("draft"), draft.value);
};
window.addEventListener("resize", sizeInput);
function swipe(target: HTMLElement, finish: (dx: number, dy: number) => void) {
  let start: { x: number; y: number } | null = null;
  target.addEventListener(
    "touchstart",
    (e) => {
      const t = e.touches[0];
      start = e.touches.length === 1 ? { x: t.clientX, y: t.clientY } : null;
    },
    { passive: true },
  );
  target.addEventListener("touchcancel", () => {
    start = null;
  });
  target.addEventListener(
    "touchend",
    (e) => {
      const t = e.changedTouches[0];
      if (start && t) finish(t.clientX - start.x, t.clientY - start.y);
      start = null;
    },
    { passive: true },
  );
}
function switchTurn(dx: number, dy: number) {
  if (Math.abs(dx) > 55 && Math.abs(dx) > Math.abs(dy) * 1.5) {
    const i = selected ? turns.indexOf(selected) : turns.length - 1;
    goTo(i + (dx < 0 ? 1 : -1));
  }
}
swipe(page, switchTurn);

swipe(draft, (dx, dy) => {
  if (dy < -55 && Math.abs(dy) > Math.abs(dx) * 1.5) submitPrompt();
});
async function start() {
  try {
    await loadSessions();
    const saved = Number(localStorage.getItem("misakas.session"));
    openChat(sessions.find((s) => s.id === saved)?.id ?? sessions[0].id);
    window.setInterval(() => {
      if (!document.hidden) void loadSessions().catch(() => {});
    }, 5000);
  } catch (e) {
    showError(String(e));
  }
}
void start();
