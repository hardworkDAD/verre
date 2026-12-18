import { describe, expect, it } from "vitest";
import { normalizeSshHost, sanitizeSshHosts } from "./sshHosts";

describe("desktop SSH hosts", () => {
  it("accepts aliases and user@host with a valid remote port", () => {
    expect(normalizeSshHost(" alice@build.example ", 47600)).toEqual({
      destination: "alice@build.example", verrePort: 47600,
    });
    expect(normalizeSshHost("build", 1)?.destination).toBe("build");
  });

  it("rejects SSH flags, addresses with secrets, and bad ports", () => {
    for (const host of ["-oProxyCommand=cmd", "alice@-o", "ssh://host", "alice:secret@host", "host\ncommand"]) {
      expect(normalizeSshHost(host, 47600)).toBeNull();
    }
    for (const port of [0, 65536, 22.5, Number.NaN]) {
      expect(normalizeSshHost("build", port)).toBeNull();
    }
  });

  it("keeps eight distinct hosts and never retains token fields", () => {
    const host = { destination: "build", verrePort: 47600 };
    const other = Array.from({ length: 12 }, (_, i) => ({ destination: `host-${i}`, verrePort: 47600 }));
    const recent = sanitizeSshHosts([{ ...host, token: "secret" }, host, null, ...other]);
    expect(recent).toHaveLength(8);
    expect(recent[0]).toEqual(host);
    expect(recent[1]).toEqual(other[0]);
  });
});
