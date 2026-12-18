import { describe, expect, it } from "vitest";
import { attachmentReference, includeAttachmentReferences } from "./attachmentReferences";

describe("attachment references", () => {
  const path = "/home/me/.verre/attachments/drop-123abc/attached-参数 #1.yaml";
  it("adds the exact remote path to the user message, not just the file card", () => {
    expect(includeAttachmentReferences("Read this file.", [path])).toBe("Read this file.\n\n@" + path);
  });
  it("lets an attachment-only message reach text-only backends", () => {
    expect(includeAttachmentReferences(" ", [path])).toBe("@" + path);
  });
  it("keeps repeated and already mentioned paths from duplicating", () => {
    expect(includeAttachmentReferences("Look @" + path + " please", [path, path, "/tmp/b"])).toBe(
      "Look @" + path + " please\n\n@/tmp/b",
    );
    expect(includeAttachmentReferences("Read @/tmp/ab", ["/tmp/a"])).toBe("Read @/tmp/ab\n\n@/tmp/a");
  });
  it("keeps the prompt unchanged without attachments and encodes control characters", () => {
    expect(includeAttachmentReferences("  hi  ", [])).toBe("  hi  ");
    expect(attachmentReference("/a\nb")).toBe('@"' + "/a\\nb" + '"');
  });
});
