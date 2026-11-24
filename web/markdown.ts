declare function markdownit(options: { html: boolean; linkify: boolean }): {
  render(source: string): string;
};
const markdown = markdownit({ html: false, linkify: true });
export const bubbleSource = new WeakMap<Element, string>();
export function generatedImageUrl(session: number, item: string) {
  return (
    "/api/generated-image?" +
    new URLSearchParams({ session: String(session), item })
  );
}
function generatedItemForPath(paths: Map<string, string>, href: string) {
  if (!href.startsWith("/")) return;
  try {
    const path = decodeURIComponent(href);
    return paths.get(path);
  } catch {
    return;
  }
}
const contexts = new WeakMap<Element, Attachments>();
export type Attachments = { session: number; paths: Map<string, string> };
export function renderMarkdown(
  node: Element,
  source: string,
  attachments: Attachments,
) {
  if (bubbleSource.get(node) === source && contexts.get(node) === attachments)
    return;
  const template = document.createElement("template");
  template.innerHTML = markdown.render(source);
  for (const link of Array.from(
    template.content.querySelectorAll<HTMLAnchorElement>("a[href]"),
  )) {
    const href = link.getAttribute("href")!;
    const item = generatedItemForPath(attachments.paths, href);
    if (item) {
      link.href = generatedImageUrl(attachments.session, item);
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
      url.origin === location.origin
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
    const item = generatedItemForPath(attachments.paths, src);
    if (item) {
      img.src = generatedImageUrl(attachments.session, item);
      continue;
    }
    let url: URL;
    try {
      url = new URL(src, document.baseURI);
    } catch {
      img.remove();
      continue;
    }
    if (url.origin !== location.origin && url.protocol !== "data:") {
      const label = img.alt || "Open external image";
      const parent = img.closest("a");
      if (parent) img.replaceWith(document.createTextNode(label));
      else if (["http:", "https:"].includes(url.protocol)) {
        const link = document.createElement("a");
        link.href = url.href;
        link.target = "_blank";
        link.rel = "noopener noreferrer";
        link.textContent = label;
        img.replaceWith(link);
      } else img.replaceWith(document.createTextNode(label));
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
  contexts.set(node, attachments);
  bubbleSource.set(node, source);
}
