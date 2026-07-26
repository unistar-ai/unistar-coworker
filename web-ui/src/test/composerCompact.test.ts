import { describe, expect, it } from "vitest";
import {
  COMPOSER_COMPACT_ENTER_PX,
  COMPOSER_COMPACT_EXIT_PX,
  nextComposerCompact,
} from "../tabs/chat/composerCompact";

describe("nextComposerCompact", () => {
  it("stays expanded until past enter threshold", () => {
    expect(nextComposerCompact(false, COMPOSER_COMPACT_ENTER_PX)).toBe(false);
    expect(nextComposerCompact(false, COMPOSER_COMPACT_ENTER_PX + 1)).toBe(true);
  });

  it("stays compact until below exit threshold", () => {
    expect(nextComposerCompact(true, COMPOSER_COMPACT_EXIT_PX + 1)).toBe(true);
    expect(nextComposerCompact(true, COMPOSER_COMPACT_EXIT_PX)).toBe(false);
  });

  it("does not flip when viewport height shifts by composer chrome (~40px)", () => {
    // Simulates: expanded at enter+1 → compact → distance drops by 40px
    // from flex sibling resize; must remain compact (hysteresis gap > 40).
    const afterEnter = COMPOSER_COMPACT_ENTER_PX + 1;
    const afterLayoutShrink = afterEnter - 40;
    expect(nextComposerCompact(false, afterEnter)).toBe(true);
    expect(nextComposerCompact(true, afterLayoutShrink)).toBe(true);
    expect(COMPOSER_COMPACT_ENTER_PX - COMPOSER_COMPACT_EXIT_PX).toBeGreaterThan(40);
  });
});
