import type { Item } from "~/api/types";

export interface HistoryPage {
  items: Item[];
  hasMore: boolean;
}

export const HISTORY_WINDOW_ITEMS = 1200;
export const HISTORY_TRIM_THRESHOLD = 1400;
export const HISTORY_TAIL_ITEMS = 200;
/** Hard safety ceiling when a single folded work group spans more items than the soft window. */
export const HISTORY_HARD_MAX_ITEMS = 10_000;

export interface MergeOlderOptions {
  /** Newest item ordinal that must remain loaded (e.g. end of the rendered row window). */
  keepEndOrdinal?: number;
  /** Explicit user clicks may move past the hard cap by trimming the far end; auto preloads stall instead. */
  allowEvictAnchor?: boolean;
}

export interface MergeNewerOptions {
  /** Oldest item ordinal that must remain loaded (e.g. start of the rendered row window). */
  keepStartOrdinal?: number;
  /** Explicit user clicks may move past the hard cap by trimming the far end; auto scans stop instead. */
  allowEvictAnchor?: boolean;
}

export type HistoryWindowUpdate =
  | { kind: "capped" }
  | {
      kind: "updated";
      items?: Item[];
      hasMore?: boolean;
      history?: HistoryPage | undefined;
      replaceHistory?: boolean;
    };

function indexAfterOrdinal(items: Item[], ordinal: number): number {
  let count = 0;
  for (let i = items.length - 1; i >= 0; i -= 1) {
    if (items[i]!.ordinal <= ordinal) {
      count = i + 1;
      break;
    }
  }
  return count;
}

function firstIndexAtOrAfter(items: Item[], ordinal: number): number {
  for (let i = 0; i < items.length; i += 1) {
    if (items[i]!.ordinal >= ordinal) return i;
  }
  return items.length;
}

/** Whether another automatic older fetch would only exceed the hard cap without any safe trim room. */
export function olderLoadWouldCap(
  base: Item[],
  options?: MergeOlderOptions,
): boolean {
  if (options?.allowEvictAnchor || base.length < HISTORY_HARD_MAX_ITEMS) return false;
  if (options?.keepEndOrdinal === undefined) return false;
  const lastOrdinal = base.at(-1)?.ordinal;
  return lastOrdinal !== undefined && lastOrdinal <= options.keepEndOrdinal;
}

/**
 * Merges a newly fetched older page into the active timeline (`history` or live `items`).
 * Keeps any items through `keepEndOrdinal` so a long folded work group above the reader never
 * evicts the currently visible message.
 */
export function mergeOlderPage(
  currentItems: Item[],
  currentHistory: HistoryPage | undefined,
  fetchedItems: Item[],
  resultHasMore: boolean,
  options?: MergeOlderOptions,
): HistoryWindowUpdate {
  const base = currentHistory?.items ?? currentItems;
  const known = new Set(base.map((item) => item.id));
  const items = [...fetchedItems.filter((item) => !known.has(item.id)), ...base];
  const trimThreshold = currentHistory ? HISTORY_WINDOW_ITEMS : HISTORY_TRIM_THRESHOLD;

  if (items.length <= trimThreshold) {
    if (currentHistory) {
      return { kind: "updated", history: { items, hasMore: resultHasMore }, replaceHistory: true };
    }
    return { kind: "updated", items, hasMore: resultHasMore };
  }

  const protectedCount = options?.keepEndOrdinal !== undefined ? indexAfterOrdinal(items, options.keepEndOrdinal) : 0;
  const keepCount = Math.max(HISTORY_WINDOW_ITEMS, protectedCount);
  const canTrimSafely = currentHistory
    ? keepCount < items.length
    : items.length - keepCount >= HISTORY_TAIL_ITEMS;

  if (canTrimSafely) {
    return sliceOlderWindow(currentItems, currentHistory, items, keepCount, resultHasMore);
  }

  if (items.length <= HISTORY_HARD_MAX_ITEMS) {
    if (currentHistory) {
      return { kind: "updated", history: { items, hasMore: resultHasMore }, replaceHistory: true };
    }
    return { kind: "updated", items, hasMore: resultHasMore };
  }

  if (!options?.allowEvictAnchor) {
    return { kind: "capped" };
  }

  return sliceOlderWindow(currentItems, currentHistory, items, HISTORY_WINDOW_ITEMS, resultHasMore);
}

function sliceOlderWindow(
  currentItems: Item[],
  currentHistory: HistoryPage | undefined,
  items: Item[],
  keepCount: number,
  resultHasMore: boolean,
): HistoryWindowUpdate {
  const older = items.slice(0, keepCount);
  const lastOlder = older.at(-1);
  if (!lastOlder) {
    return currentHistory
      ? { kind: "updated", history: { items, hasMore: resultHasMore }, replaceHistory: true }
      : { kind: "updated", items, hasMore: resultHasMore };
  }
  if (currentHistory) {
    return { kind: "updated", history: { items: older, hasMore: resultHasMore }, replaceHistory: true };
  }
  const tail = currentItems.filter((item) => item.ordinal > lastOlder.ordinal).slice(-HISTORY_TAIL_ITEMS);
  if (tail.length === 0) {
    return { kind: "updated", items, hasMore: resultHasMore };
  }
  return {
    kind: "updated",
    items: tail,
    hasMore: true,
    history: { items: older, hasMore: resultHasMore },
    replaceHistory: true,
  };
}

function computeSafePrefixTrim(items: Item[], keepStartOrdinal?: number): number {
  const rawStart = Math.max(0, items.length - HISTORY_WINDOW_ITEMS);
  if (rawStart === 0 || keepStartOrdinal === undefined) return rawStart;
  return Math.min(rawStart, firstIndexAtOrAfter(items, keepStartOrdinal));
}

/**
 * Merges a newly fetched newer page into the detached `history` window (or rejoins `currentItems`
 * when `!pageHasMore`). Keeps any items at or after `keepStartOrdinal` so stepping forward across
 * a long folded work group never evicts the reader's visible anchor.
 */
export function mergeNewerPage(
  currentItems: Item[],
  currentHistory: HistoryPage,
  fetchedItems: Item[],
  pageHasMore: boolean,
  options?: MergeNewerOptions,
): HistoryWindowUpdate {
  const knownHistory = new Set(currentHistory.items.map((item) => item.id));
  const appended = fetchedItems.filter((item) => !knownHistory.has(item.id));
  const combined = [...currentHistory.items, ...appended];

  if (!pageHasMore) {
    const knownTail = new Set(currentItems.map((item) => item.id));
    const merged = [...combined.filter((item) => !knownTail.has(item.id)), ...currentItems];
    const trimStart =
      merged.length > HISTORY_TRIM_THRESHOLD ? computeSafePrefixTrim(merged, options?.keepStartOrdinal) : 0;
    const items = trimStart > 0 ? merged.slice(trimStart) : merged;
    return {
      kind: "updated",
      history: undefined,
      replaceHistory: true,
      items,
      hasMore: currentHistory.hasMore || trimStart > 0,
    };
  }

  const trimStart = computeSafePrefixTrim(combined, options?.keepStartOrdinal);
  const kept = trimStart > 0 ? combined.slice(trimStart) : combined;
  if (kept.length > HISTORY_HARD_MAX_ITEMS) {
    if (!options?.allowEvictAnchor) {
      return { kind: "capped" };
    }
    const trimmed = combined.slice(-HISTORY_WINDOW_ITEMS);
    return {
      kind: "updated",
      history: {
        items: trimmed,
        hasMore: currentHistory.hasMore || combined.length > HISTORY_WINDOW_ITEMS,
      },
      replaceHistory: true,
    };
  }

  return {
    kind: "updated",
    history: {
      items: kept,
      hasMore: currentHistory.hasMore || trimStart > 0,
    },
    replaceHistory: true,
  };
}
