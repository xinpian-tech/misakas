import type { Identity, Thread, WakeEntry, WakePlan } from '../types/models';

const IDENT_CHAR_RE = /[A-Za-z0-9._~-]/;
const NAME_CONT_RE = /[A-Za-z0-9_~-]/;

export interface ParsedIdentityAddress {
  canonical: string;
  name: string;
  uuid: string | null;
  site: string;
  shortAtSite: string;
}

/**
 * Parse a canonical v2 `<name>@<site>~<id>` (or legacy `<name>~<id>@<site>` / `<name>@<site>`) identity address.
 */
export function parseIdentityAddress(raw: string): ParsedIdentityAddress {
  const canonical = raw.trim().replace(/^@+/, '');
  const atIdx = canonical.indexOf('@');
  if (atIdx === -1) {
    const tildeIdx = canonical.indexOf('~');
    const name = tildeIdx === -1 ? canonical : canonical.slice(0, tildeIdx);
    const maybeUuid = tildeIdx === -1 ? '' : canonical.slice(tildeIdx + 1);
    return {
      canonical,
      name,
      uuid: maybeUuid.length > 0 ? maybeUuid : null,
      site: '',
      shortAtSite: name,
    };
  }
  const local = canonical.slice(0, atIdx);
  const rest = canonical.slice(atIdx + 1);
  const restTildeIdx = rest.indexOf('~');
  if (restTildeIdx !== -1) {
    const site = rest.slice(0, restTildeIdx);
    const maybeUuid = rest.slice(restTildeIdx + 1);
    const uuid = maybeUuid.length > 0 ? maybeUuid : null;
    const shortAtSite = site ? `${local}@${site}` : local;
    return {
      canonical,
      name: local,
      uuid,
      site,
      shortAtSite,
    };
  }
  const localTildeIdx = local.indexOf('~');
  const name = localTildeIdx === -1 ? local : local.slice(0, localTildeIdx);
  const maybeUuid = localTildeIdx === -1 ? '' : local.slice(localTildeIdx + 1);
  const uuid = maybeUuid.length > 0 ? maybeUuid : null;
  const shortAtSite = rest ? `${name}@${rest}` : name;
  return {
    canonical,
    name,
    uuid,
    site: rest,
    shortAtSite,
  };
}

/**
 * Returns true if `raw` is a v2 deleted-account sentinel (`deleted@<site>~<deleted_uuid>`).
 */
export function isDeletedSentinelAddress(raw: string): boolean {
  const parsed = parseIdentityAddress(raw);
  return (
    parsed.name.toLowerCase() === 'deleted' &&
    parsed.site.length > 0 &&
    parsed.uuid !== null
  );
}

function isValidAfterToken(rest: string, len: number): boolean {
  if (len >= rest.length) return true;
  const next = rest[len];
  if (!next) return true;
  if (next === '@') return false;
  if (NAME_CONT_RE.test(next)) return false;
  if (next === '.') {
    const afterDot = rest[len + 1];
    if (afterDot && NAME_CONT_RE.test(afterDot)) {
      return false;
    }
  }
  return true;
}

/**
 * Extract deduplicated identity addresses mentioned in markdown text.
 * Ignores fenced code blocks and inline code spans.
 * Matches `@name@site` (longest/exact first) and shorthand `@name` safely.
 */
export function extractMentions(text: string, identities: Identity[]): string[] {
  if (!text || identities.length === 0) return [];

  const stripped = text
    .replace(/```[\s\S]*?```/g, ' ')
    .replace(/`[^`]*`/g, ' ');

  const byAddress = [...identities].sort((a, b) => b.address.length - a.address.length);
  const byShortAtSite = identities
    .map((id) => {
      const parsed = parseIdentityAddress(id.address);
      const shortAtSite = parsed.site ? `${parsed.name}@${parsed.site}` : parsed.name;
      return { id, shortAtSite };
    })
    .filter((entry) => entry.shortAtSite.length > 0)
    .sort((a, b) => b.shortAtSite.length - a.shortAtSite.length);

  const byNameEntries: { id: Identity; name: string }[] = [];
  for (const id of identities) {
    const parsed = parseIdentityAddress(id.address);
    if (id.name) {
      byNameEntries.push({ id, name: id.name });
    }
    if (parsed.name && parsed.name !== id.name) {
      byNameEntries.push({ id, name: parsed.name });
    }
  }
  byNameEntries.sort((a, b) => b.name.length - a.name.length);

  const found: string[] = [];
  const seen = new Set<string>();

  for (let i = 0; i < stripped.length; i++) {
    if (stripped[i] !== '@') continue;
    if (i > 0) {
      const prev = stripped[i - 1];
      if (prev && (prev === '@' || IDENT_CHAR_RE.test(prev))) {
        continue;
      }
    }

    const rest = stripped.slice(i + 1);
    const restLower = rest.toLowerCase();
    let matched: Identity | undefined;
    let matchedLen = 0;

    // 1. Exact @name~uuid@site or @name@site match (longest first)
    for (const id of byAddress) {
      if (rest.startsWith(id.address) && isValidAfterToken(rest, id.address.length)) {
        matched = id;
        matchedLen = id.address.length;
        break;
      }
    }

    // 2. Case-insensitive @name~uuid@site or @name@site fallback
    if (!matched) {
      for (const id of byAddress) {
        const addrLower = id.address.toLowerCase();
        if (restLower.startsWith(addrLower) && isValidAfterToken(rest, id.address.length)) {
          matched = id;
          matchedLen = id.address.length;
          break;
        }
      }
    }

    // 3. Exact @name@site shortAtSite fallback
    if (!matched) {
      for (const entry of byShortAtSite) {
        if (
          rest.startsWith(entry.shortAtSite) &&
          isValidAfterToken(rest, entry.shortAtSite.length)
        ) {
          matched = entry.id;
          matchedLen = entry.shortAtSite.length;
          break;
        }
      }
    }

    // 4. Case-insensitive @name@site shortAtSite fallback
    if (!matched) {
      for (const entry of byShortAtSite) {
        const shortLower = entry.shortAtSite.toLowerCase();
        if (
          restLower.startsWith(shortLower) &&
          isValidAfterToken(rest, entry.shortAtSite.length)
        ) {
          matched = entry.id;
          matchedLen = entry.shortAtSite.length;
          break;
        }
      }
    }

    // 5. Exact shorthand @name match (longest first)
    if (!matched) {
      for (const entry of byNameEntries) {
        if (rest.startsWith(entry.name) && isValidAfterToken(rest, entry.name.length)) {
          matched = entry.id;
          matchedLen = entry.name.length;
          break;
        }
      }
    }

    // 6. Case-insensitive shorthand @name fallback
    if (!matched) {
      for (const entry of byNameEntries) {
        const nameLower = entry.name.toLowerCase();
        if (restLower.startsWith(nameLower) && isValidAfterToken(rest, entry.name.length)) {
          matched = entry.id;
          matchedLen = entry.name.length;
          break;
        }
      }
    }

    if (matched) {
      if (!seen.has(matched.address)) {
        seen.add(matched.address);
        found.push(matched.address);
      }
      i += matchedLen;
    }
  }

  return found;
}

export interface ComputeWakePlanOptions {
  /** When true (replying to a specific post), wake all subscribed thread agents so they may reply or emit `[NO_REPLY]`. */
  isReply?: boolean;
}

/**
 * Compute which agents and humans will be woken/notified by posting `draftText`.
 */
export function computeWakePlan(
  thread: Thread,
  draftText: string,
  authorAddress: string,
  identities: Identity[],
  skippedMap?: Record<string, boolean>,
  options?: ComputeWakePlanOptions,
): WakePlan {
  const byAddr = new Map<string, Identity>();
  for (const id of identities) {
    byAddr.set(id.address, id);
  }

  const mentions = extractMentions(draftText, identities);
  const agents: WakeEntry[] = [];
  const humans: WakeEntry[] = [];
  const seenAgents = new Set<string>();
  const seenHumans = new Set<string>();

  for (const addr of mentions) {
    if (addr === authorAddress) continue;
    const id = byAddr.get(addr);
    if (!id || id.archived) continue;
    const skipped = Boolean(skippedMap?.[addr]);
    if (id.kind === 'agent') {
      if (!seenAgents.has(addr)) {
        seenAgents.add(addr);
        agents.push({ address: addr, reason: 'mention', skipped });
      }
    } else if (!seenHumans.has(addr)) {
      seenHumans.add(addr);
      humans.push({ address: addr, reason: 'mention', skipped });
    }
  }

  for (const participant of thread.participants) {
    if (!participant.subscribed) continue;
    if (participant.address === authorAddress) continue;
    const id = byAddr.get(participant.address);
    if (!id || id.archived) continue;
    const skipped = Boolean(skippedMap?.[participant.address]);

    if (id.kind === 'agent') {
      const policy = participant.triggerPolicy as string | undefined;
      if ((policy === 'auto' || policy === 'free') && !seenAgents.has(participant.address)) {
        seenAgents.add(participant.address);
        agents.push({ address: participant.address, reason: 'auto-subscribe', skipped });
      } else if (options?.isReply && !seenAgents.has(participant.address)) {
        seenAgents.add(participant.address);
        agents.push({ address: participant.address, reason: 'thread-reply', skipped });
      }
    } else if (!seenHumans.has(participant.address)) {
      seenHumans.add(participant.address);
      humans.push({ address: participant.address, reason: 'subscriber', skipped });
    }
  }

  return { agents, humans };
}
