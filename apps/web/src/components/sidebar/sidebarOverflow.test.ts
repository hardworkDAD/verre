import { describe, expect, it } from "vitest";
import {
  computeExpandedPillLayout,
  SIDEBAR_OVERFLOW_MAX_EXTRA_PX,
  SIDEBAR_OVERFLOW_MIN_GAIN_PX,
  SIDEBAR_OVERFLOW_VIEWPORT_MARGIN_PX,
} from "./sidebarOverflow";

describe("computeExpandedPillLayout", () => {
  it("does not expand when the full row fits inside the sidebar width", () => {
    expect(
      computeExpandedPillLayout({
        baseLeft: 8,
        baseWidth: 232,
        intrinsicWidth: 180,
        viewportWidth: 1280,
      }),
    ).toEqual({ expanded: false, width: 232, clipped: false });
  });

  it("ignores sub-threshold jitter within the minimum gain", () => {
    expect(
      computeExpandedPillLayout({
        baseLeft: 8,
        baseWidth: 232,
        intrinsicWidth: 232 + SIDEBAR_OVERFLOW_MIN_GAIN_PX - 0.5,
        viewportWidth: 1280,
      }),
    ).toEqual({ expanded: false, width: 232, clipped: false });
  });

  it("expands cleanly to reveal fractional-font truncated labels without clipping", () => {
    expect(
      computeExpandedPillLayout({
        baseLeft: 8,
        baseWidth: 232.5,
        intrinsicWidth: 348.2,
        viewportWidth: 1280,
      }),
    ).toEqual({ expanded: true, width: 349, clipped: false });
  });

  it("caps very long titles at baseWidth + maxExtra and flags clipped fade", () => {
    const result = computeExpandedPillLayout({
      baseLeft: 8,
      baseWidth: 240,
      intrinsicWidth: 820,
      viewportWidth: 1600,
    });
    expect(result).toEqual({
      expanded: true,
      width: 240 + SIDEBAR_OVERFLOW_MAX_EXTRA_PX,
      clipped: true,
    });
  });

  it("clamps to the viewport right margin on narrow windows", () => {
    const result = computeExpandedPillLayout({
      baseLeft: 8,
      baseWidth: 240,
      intrinsicWidth: 460,
      viewportWidth: 340,
    });
    expect(result).toEqual({
      expanded: true,
      width: 340 - 8 - SIDEBAR_OVERFLOW_VIEWPORT_MARGIN_PX,
      clipped: true,
    });
  });

  it("does not expand when a narrow viewport has no extra room beyond the row", () => {
    expect(
      computeExpandedPillLayout({
        baseLeft: 8,
        baseWidth: 240,
        intrinsicWidth: 320,
        viewportWidth: 260,
      }),
    ).toEqual({ expanded: false, width: 240, clipped: false });
  });

  it("handles zero-width degenerate inputs safely", () => {
    expect(
      computeExpandedPillLayout({
        baseLeft: 0,
        baseWidth: 0,
        intrinsicWidth: 100,
        viewportWidth: 1280,
      }),
    ).toEqual({ expanded: false, width: 0, clipped: false });
  });
});
