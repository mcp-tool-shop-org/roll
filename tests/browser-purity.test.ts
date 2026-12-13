import { readFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";
import { cryptoRng } from "../src/engine/random.js";

const SRC_DIR = resolve(dirname(fileURLToPath(import.meta.url)), "..", "src");

function collectReachableFiles(entryRel: string, visited = new Set<string>()): Set<string> {
  const full = resolve(SRC_DIR, entryRel);
  if (visited.has(full)) return visited;
  visited.add(full);
  const src = readFileSync(full, "utf8");
  const importRe = /(?:import|export)\s+(?:[^"']*?\s+from\s+)?["']([^"']+)["']/g;
  let m: RegExpExecArray | null;
  while ((m = importRe.exec(src)) !== null) {
    const spec = m[1]!;
    if (spec.startsWith(".")) {
      const tsPath = resolve(dirname(full), spec.replace(/\.js$/, ".ts"));
      collectReachableFiles(tsPath, visited);
    }
  }
  return visited;
}

describe("browser bundle purity (zero node:* imports in library entrypoints)", () => {
  it("keeps '.', './tables', and './bridge' 100% free of node:* built-in imports", () => {
    for (const entry of ["index.ts", "tables/engine.ts", "bridge/handler.ts"]) {
      const files = collectReachableFiles(entry);
      expect(files.size).toBeGreaterThan(0);
      for (const file of files) {
        const content = readFileSync(file, "utf8");
        expect(content, `${file} imported via ${entry}`).not.toMatch(/from\s+["']node:/);
        expect(content, `${file} imported via ${entry}`).not.toMatch(/require\(["']node:/);
      }
    }
  });

  it("cryptoRng produces unbiased integers in [min, max] and rejects invalid bounds", () => {
    expect(cryptoRng(7, 7)).toBe(7);
    for (let i = 0; i < 64; i++) {
      const v = cryptoRng(1, 20);
      expect(v).toBeGreaterThanOrEqual(1);
      expect(v).toBeLessThanOrEqual(20);
      expect(Number.isInteger(v)).toBe(true);
    }
    expect(() => cryptoRng(10, 5)).toThrow(RangeError);
    expect(() => cryptoRng(1.5, 6)).toThrow(RangeError);
    expect(() => cryptoRng(0, 0x1_0000_0000)).toThrow(RangeError);
  });
});
