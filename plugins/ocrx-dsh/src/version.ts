// Single source of the plugin version for doctor/command faces (the
// workspace version lives in Cargo.toml; the plugin package.json mirrors it
// every release — runbook §2). Read once from the package root, located by
// walking up (lib/ when installed, test-dist/src/ when tests run).
import { existsSync, readFileSync } from 'node:fs';
import path from 'node:path';

let cached: string | null = null;

/** The plugin's own package version (never hardcoded — no release drift). */
export function pluginVersion(): string {
  if (cached === null) {
    let version = 'unknown';
    let dir = __dirname;
    for (let depth = 0; depth < 6; depth += 1) {
      const manifest = path.join(dir, 'package.json');
      if (existsSync(manifest)) {
        try {
          version =
            (JSON.parse(readFileSync(manifest, 'utf8')) as { version?: string }).version ?? 'unknown';
        } catch {
          version = 'unknown';
        }
        break;
      }
      const parent = path.dirname(dir);
      if (parent === dir) break;
      dir = parent;
    }
    cached = version;
  }
  return cached;
}
