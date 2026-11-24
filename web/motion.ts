// The depth carriage carries the whole track. The track moves both sheets in
// one transform so their spacing and speed stay identical through the slide.
const reduced = matchMedia("(prefers-reduced-motion: reduce)");
type Navigation = () => {
  direction: number;
  promptOrigin?: DOMRect;
  apply: () => void;
} | null;
let busy = false;
let latest: Navigation | null = null;
const active = new Set<Animation>();
reduced.addEventListener("change", () => {
  if (reduced.matches) for (const animation of active) animation.finish();
});

function mount(track: HTMLElement, direction: number) {
  const depth = track.parentElement!;
  const live = track.querySelector<HTMLElement>("#page")!.parentElement!;
  const previous = track.querySelector<HTMLElement>(".previous-slot")!;
  const next = track.querySelector<HTMLElement>(".next-slot")!;
  const trailing = direction > 0 ? previous : next;
  const incoming = direction > 0 ? next : previous;
  const incomingTurn = incoming.dataset.turn;
  const incomingScroll =
    incoming.querySelector(".response-stack")?.scrollTop ?? 0;
  const oldTurn = live.dataset.turn;
  const oldScroll = live.querySelector(".response-stack")!.scrollTop;
  const offset = (slot: number) => `translateX(${slot * 100}%)`;
  const copies: HTMLElement[] = [];
  for (const [i, source] of [live, trailing].entries()) {
    if (source.hidden) continue;
    const copy = source.cloneNode(true) as HTMLElement;
    copy.removeAttribute("id");
    copy.inert = true;
    copy.setAttribute("aria-hidden", "true");
    copy.style.transform = offset(-direction * (i + 1));
    track.append(copy);
    const originals = source.querySelectorAll("*");
    copy.querySelectorAll("*").forEach((node, j) => {
      node.removeAttribute("id");
      node.scrollTop = originals[j].scrollTop;
      node.scrollLeft = originals[j].scrollLeft;
    });
    copies.push(copy);
  }
  trailing.style.visibility = "hidden";
  live.inert = true;
  async function run() {
    const easing = "cubic-bezier(.32,0,.18,1)";
    const recessed =
      "translateY(max(-18px, calc(0px - var(--turn-top)))) translateZ(-12px)";
    const flush = "translateY(0px) translateZ(0px)";
    if (incomingTurn === live.dataset.turn)
      live.querySelector(".response-stack")!.scrollTop = incomingScroll;
    track.style.transform = offset(direction);
    const held: Animation[] = [];
    async function stage(
      node: HTMLElement,
      from: string,
      to: string,
      ms: number,
    ) {
      const animation = node.animate([{ transform: from }, { transform: to }], {
        duration: reduced.matches ? 0 : ms,
        easing,
        fill: "forwards",
      });
      active.add(animation);
      held.push(animation);
      try {
        await animation.finished;
      } finally {
        active.delete(animation);
      }
    }
    try {
      await stage(depth, flush, recessed, 130);
      await stage(track, offset(direction), offset(0), 530);
      await stage(depth, recessed, flush, 160);
    } finally {
      for (const copy of copies) copy.remove();
      track.style.removeProperty("transform");
      trailing.style.removeProperty("visibility");
      const preview = trailing.querySelector(".response-stack");
      if (preview && trailing.dataset.turn === oldTurn)
        preview.scrollTop = oldScroll;
      live.inert = false;
      for (const a of held) a.cancel();
    }
  }
  return run;
}

async function animateDelivery(origin: DOMRect, sliding: boolean) {
  if (reduced.matches) return;
  const prompt = document.getElementById("prompt")!;
  if (prompt.hidden) return;
  const target = prompt.getBoundingClientRect();
  const bubble = document.createElement("div");
  bubble.className = "turn-prompt prompt-flight";
  bubble.setAttribute("aria-hidden", "true");
  const content = document.getElementById("promptContent")!;
  const sentText = content.textContent;
  const copy = content.cloneNode(true) as HTMLElement;
  copy.removeAttribute("id");
  bubble.inert = true;
  bubble.append(copy);
  Object.assign(bubble.style, {
    left: target.left + "px",
    top: target.top + "px",
    width: target.width + "px",
    height: target.height + "px",
  });
  document.body.append(bubble);
  const dx = origin.left + origin.width / 2 - target.left - target.width / 2;
  const dy = origin.top + origin.height / 2 - target.top - target.height / 2;
  const duration = sliding ? 820 : 360;
  const flight = bubble.animate(
    [
      { transform: `translate(${dx}px, ${dy}px)`, opacity: 0 },
      { opacity: 1, offset: 0.2 },
      { transform: "translate(0, 0)", opacity: 1 },
    ],
    { duration, easing: "cubic-bezier(.32,0,.18,1)" },
  );
  const line = document.querySelector<HTMLElement>(".history-line")!;
  const connect = line.animate(
    [
      { clipPath: "inset(0 100% 0 0)" },
      { clipPath: "inset(0 100% 0 0)", offset: 0.55 },
      { clipPath: "inset(0 0% 0 0)" },
    ],
    { duration, fill: "both" },
  );
  prompt.style.visibility = "hidden";
  for (const animation of [flight, connect]) active.add(animation);
  const finish = () => {
    flight.finish();
    connect.finish();
  };
  const changed = new MutationObserver(() => {
    if (prompt.hidden || content.textContent !== sentText) finish();
  });
  changed.observe(prompt, {
    childList: true,
    attributes: true,
    attributeFilter: ["hidden"],
  });
  window.addEventListener("resize", finish);
  try {
    await Promise.all([flight.finished, connect.finished]);
  } finally {
    changed.disconnect();
    window.removeEventListener("resize", finish);
    prompt.style.removeProperty("visibility");
    bubble.remove();
    for (const animation of [flight, connect]) {
      active.delete(animation);
      animation.cancel();
    }
  }
}

// A submission must run synchronously, even while a navigation animation is busy.
export function transitionSubmission(
  apply: () => void,
  promptOrigin?: DOMRect,
) {
  if (busy || reduced.matches) {
    apply();
    return;
  }
  void navigate(() => ({ direction: 1, promptOrigin, apply }));
}

export async function navigate(request: Navigation) {
  latest = request;
  if (busy) return;
  busy = true;
  try {
    while (latest) {
      const next: Navigation = latest;
      latest = null;
      const step = next();
      if (!step) continue;
      if (reduced.matches) {
        step.apply();
        continue;
      }
      const slide = document.getElementById("historyDeck")!.hidden
        ? null
        : mount(document.getElementById("turnTrack")!, step.direction);
      try {
        step.apply();
      } finally {
        const delivery =
          step.promptOrigin &&
          animateDelivery(step.promptOrigin, Boolean(slide));
        await Promise.all([delivery, slide?.()]);
      }
    }
  } finally {
    busy = false;
  }
}
