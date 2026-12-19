import { describe, expect, it } from "vitest";
import type { Item } from "~/api/types";
import {
  HISTORY_HARD_MAX_ITEMS,
  HISTORY_TAIL_ITEMS,
  HISTORY_WINDOW_ITEMS,
  type HistoryPage,
  mergeNewerPage,
  mergeOlderPage,
  olderLoadWouldCap,
} from "./timelineWindow";

function noticeItem(ordinal: number): Item {
  return {
    type: "notice",
    id: `item-${ordinal}`,
    ordinal,
    ts: null,
    turnId: null,
    level: "info",
    text: `step ${ordinal}`,
    detail: null,
  };
}

function messageItem(ordinal: number, text = `msg ${ordinal}`): Item {
  return {
    type: "agent_message",
    id: `msg-${ordinal}`,
    ordinal,
    ts: null,
    turnId: null,
    text,
    streaming: false,
  };
}

function range(start: number, endInclusive: number, factory: (ordinal: number) => Item = noticeItem): Item[] {
  const out: Item[] = [];
  for (let ordinal = start; ordinal <= endInclusive; ordinal += 1) {
    out.push(factory(ordinal));
  }
  return out;
}

describe("timeline history windowing", () => {
  it("keeps live items connected while below the trim threshold", () => {
    const current = range(200, 399);
    const older = range(0, 199);
    const update = mergeOlderPage(current, undefined, older, false, { keepEndOrdinal: 399 });
    expect(update.kind).toBe("updated");
    if (update.kind !== "updated") return;
    expect(update.replaceHistory).toBeUndefined();
    expect(update.items?.length).toBe(400);
    expect(update.items?.[0]?.ordinal).toBe(0);
    expect(update.hasMore).toBe(false);
  });

  it("trims into detached history when the reader has scrolled far above the tail", () => {
    const current = range(1600, 2999, (n) => messageItem(n));
    const older = range(1400, 1599, (n) => messageItem(n));
    const update = mergeOlderPage(current, undefined, older, true, { keepEndOrdinal: 1699 });
    expect(update.kind).toBe("updated");
    if (update.kind !== "updated") return;
    expect(update.replaceHistory).toBe(true);
    expect(update.history?.items.length).toBe(HISTORY_WINDOW_ITEMS);
    expect(update.history?.items[0]?.ordinal).toBe(1400);
    expect(update.history?.items.at(-1)?.ordinal).toBe(2599);
    expect(update.history?.hasMore).toBe(true);
    expect(update.items?.length).toBe(HISTORY_TAIL_ITEMS);
    expect(update.items?.[0]?.ordinal).toBe(2800);
    expect(update.hasMore).toBe(true);
  });

  it("never evicts the currently visible answer while loading older pages across a long folded work group", () => {
    // 200 older messages, Message A at 200, 2000 foldable items (201..2200), Answer B at 2201.
    const all: Item[] = [
      ...range(0, 200, (n) => messageItem(n)),
      ...range(201, 2200, (n) => noticeItem(n)),
      messageItem(2201, "Final report"),
    ];
    let items = all.slice(-200);
    let history: HistoryPage | undefined;
    let hasMore = true;

    while (hasMore) {
      const base = history?.items ?? items;
      const before = base[0]!.ordinal;
      const start = Math.max(0, before - 200);
      const page = all.slice(start, before);
      const pageHasMore = start > 0;
      const update = mergeOlderPage(items, history, page, pageHasMore, {
        keepEndOrdinal: 2201,
        allowEvictAnchor: false,
      });
      expect(update.kind).toBe("updated");
      if (update.kind !== "updated") return;
      if (update.items) items = update.items;
      if (update.hasMore !== undefined) hasMore = update.hasMore;
      if (update.replaceHistory) history = update.history;

      const visible = history?.items ?? items;
      expect(visible.some((item) => item.ordinal === 2201)).toBe(true);
    }

    expect(history).toBeUndefined();
    expect(items[0]?.ordinal).toBe(0);
    expect(items.at(-1)?.ordinal).toBe(2201);
  });

  it("never evicts the reader's anchor when stepping forward across a long folded work group into the live tail", () => {
    const all: Item[] = [
      ...range(0, 200, (n) => messageItem(n)),
      ...range(201, 2200, (n) => noticeItem(n)),
      messageItem(2201, "Final report"),
    ];
    let tail = all.slice(-200); // 2002..2201
    let history: HistoryPage | undefined = { items: all.slice(150, 400), hasMore: true };
    let hasMore = true;
    const keepStartOrdinal = 200; // Message A is in view

    while (history) {
      const after = history.items.at(-1)!.ordinal;
      const before = tail[0]!.ordinal;
      const start = after + 1;
      const end = Math.min(before, start + 200);
      const page = all.slice(start, end);
      const pageHasMore = end < before;
      const update = mergeNewerPage(tail, history, page, pageHasMore, {
        keepStartOrdinal,
        allowEvictAnchor: false,
      });
      expect(update.kind).toBe("updated");
      if (update.kind !== "updated") return;
      if (update.items) tail = update.items;
      if (update.hasMore !== undefined) hasMore = update.hasMore;
      if (update.replaceHistory) history = update.history;

      const visible = history?.items ?? tail;
      expect(visible.some((item) => item.ordinal === 200)).toBe(true);
    }

    // Rejoined live tail with Message A (200), full work group, and Final report (2201) intact.
    expect(history).toBeUndefined();
    expect(hasMore).toBe(true);
    expect(tail[0]?.ordinal).toBe(200);
    expect(tail.at(-1)?.ordinal).toBe(2201);
  });

  it("trims older prefix beyond the anchor when stepping forward in detached history", () => {
    const history: HistoryPage = { items: range(0, 1199, (n) => messageItem(n)), hasMore: false };
    const tail = range(2000, 2199, (n) => messageItem(n));
    const page = range(1200, 1399, (n) => messageItem(n));
    const update = mergeNewerPage(tail, history, page, true, { keepStartOrdinal: 500 });
    expect(update.kind).toBe("updated");
    if (update.kind !== "updated") return;
    expect(update.history?.items.length).toBe(HISTORY_WINDOW_ITEMS);
    expect(update.history?.items[0]?.ordinal).toBe(200);
    expect(update.history?.items.at(-1)?.ordinal).toBe(1399);
    expect(update.history?.hasMore).toBe(true);
  });

  it("caps automatic older preloads instead of evicting the anchor past the hard ceiling, while allowing manual clicks", () => {
    const current = range(200, 200 + HISTORY_HARD_MAX_ITEMS - 1);
    expect(olderLoadWouldCap(current, { keepEndOrdinal: current.at(-1)!.ordinal, allowEvictAnchor: false })).toBe(true);
    expect(olderLoadWouldCap(current, { keepEndOrdinal: current.at(-1)!.ordinal, allowEvictAnchor: true })).toBe(false);

    const older = range(0, 199);
    const autoUpdate = mergeOlderPage(current, undefined, older, true, {
      keepEndOrdinal: current.at(-1)!.ordinal,
      allowEvictAnchor: false,
    });
    expect(autoUpdate.kind).toBe("capped");

    const manualUpdate = mergeOlderPage(current, undefined, older, true, {
      keepEndOrdinal: current.at(-1)!.ordinal,
      allowEvictAnchor: true,
    });
    expect(manualUpdate.kind).toBe("updated");
    if (manualUpdate.kind !== "updated") return;
    expect(manualUpdate.history?.items.length).toBe(HISTORY_WINDOW_ITEMS);
    expect(manualUpdate.history?.items[0]?.ordinal).toBe(0);
    expect(manualUpdate.items?.length).toBe(HISTORY_TAIL_ITEMS);
  });

  it("caps automatic newer scans past the hard ceiling, while allowing manual clicks to advance", () => {
    const history: HistoryPage = { items: range(0, HISTORY_HARD_MAX_ITEMS - 1), hasMore: true };
    const tail = range(HISTORY_HARD_MAX_ITEMS + 1000, HISTORY_HARD_MAX_ITEMS + 1199);
    const page = range(HISTORY_HARD_MAX_ITEMS, HISTORY_HARD_MAX_ITEMS + 199);

    const autoUpdate = mergeNewerPage(tail, history, page, true, {
      keepStartOrdinal: 0,
      allowEvictAnchor: false,
    });
    expect(autoUpdate.kind).toBe("capped");

    const manualUpdate = mergeNewerPage(tail, history, page, true, {
      keepStartOrdinal: 0,
      allowEvictAnchor: true,
    });
    expect(manualUpdate.kind).toBe("updated");
    if (manualUpdate.kind !== "updated") return;
    expect(manualUpdate.history?.items.length).toBe(HISTORY_WINDOW_ITEMS);
    expect(manualUpdate.history?.items.at(-1)?.ordinal).toBe(HISTORY_HARD_MAX_ITEMS + 199);
    expect(manualUpdate.history?.hasMore).toBe(true);
  });
});
