import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "fs";
import { tmpdir } from "os";
import { join } from "path";
import { afterEach, describe, expect, it } from "vitest";
import { MAX_CRASH_LOG_BYTES, rotateCrashLogIfOversized } from "./crashTracer.js";

const tempDirs: string[] = [];

afterEach(() => {
  while (tempDirs.length > 0) {
    const dir = tempDirs.pop();
    if (dir) rmSync(dir, { recursive: true, force: true });
  }
});

describe("rotateCrashLogIfOversized", () => {
  it("leaves logs below the cap untouched", () => {
    const dir = mkdtempSync(join(tmpdir(), "minutes-crash-log-"));
    tempDirs.push(dir);
    const logPath = join(dir, "mcp-crash.log");
    writeFileSync(logPath, "small line\n");

    expect(rotateCrashLogIfOversized(logPath, 1024)).toBe(false);
    expect(existsSync(logPath)).toBe(true);
    expect(existsSync(`${logPath}.1`)).toBe(false);
  });

  it("rotates oversized logs to a single .1 backup and replaces stale backups", () => {
    const dir = mkdtempSync(join(tmpdir(), "minutes-crash-log-"));
    tempDirs.push(dir);
    const logPath = join(dir, "mcp-crash.log");
    const backupPath = `${logPath}.1`;
    writeFileSync(backupPath, "older backup\n");
    writeFileSync(logPath, "x".repeat(2048));

    expect(rotateCrashLogIfOversized(logPath, 1024)).toBe(true);
    expect(existsSync(logPath)).toBe(false);
    expect(readFileSync(backupPath, "utf8")).toBe("x".repeat(2048));
  });

  it("keeps a bounded default cap", () => {
    expect(MAX_CRASH_LOG_BYTES).toBe(5 * 1024 * 1024);
  });

  it("handles missing files without throwing", () => {
    const dir = mkdtempSync(join(tmpdir(), "minutes-crash-log-"));
    tempDirs.push(dir);
    expect(rotateCrashLogIfOversized(join(dir, "missing.log"), 1024)).toBe(false);
  });
});
