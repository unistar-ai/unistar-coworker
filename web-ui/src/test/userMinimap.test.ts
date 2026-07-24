import { describe, it, expect } from "vitest";
import { buildUserMinimapItems } from "../tabs/chat/UserMinimap";

describe("buildUserMinimapItems", () => {
  it("builds a single user tick", () => {
    const items = buildUserMinimapItems(["you> hello"], {}, {});
    expect(items).toHaveLength(1);
    expect(items[0].userPreview).toBe("hello");
  });

  it("builds ticks for multiple user turns with assistant preview", () => {
    const lines = [
      "you> first question",
      "assistant> first answer about cats",
      "you> second question",
      "assistant> second answer about dogs",
    ];
    const items = buildUserMinimapItems(lines, {}, {});
    expect(items).toHaveLength(2);
    expect(items[0].userPreview).toContain("first");
    expect(items[0].assistantPreview).toContain("cats");
    expect(items[1].userPreview).toContain("second");
    expect(items[1].assistantPreview).toContain("dogs");
    expect(items[0].key).toMatch(/^you-/);
  });
});
