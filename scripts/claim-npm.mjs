#!/usr/bin/env node
/**
 * One-time helper to claim `@phil65/jsonlscan` and its platform sub-packages on npm
 * using your local `npm login` session, so you can configure OIDC Trusted Publishing
 * without creating an `NPM_TOKEN` CI secret.
 *
 * Usage:
 *   node scripts/claim-npm.mjs            # publish 0.0.0-placeholder for any unclaimed packages
 *   node scripts/claim-npm.mjs --dry-run  # print what would be claimed
 */

import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const dryRun = process.argv.includes("--dry-run");
const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const nodePkg = JSON.parse(
  fs.readFileSync(path.join(repoRoot, "crates/jsonlscan-node/package.json"), "utf8"),
);

const TARGET_SUFFIX = {
  "x86_64-unknown-linux-gnu": "linux-x64-gnu",
  "aarch64-unknown-linux-gnu": "linux-arm64-gnu",
  "x86_64-apple-darwin": "darwin-x64",
  "aarch64-apple-darwin": "darwin-arm64",
  "x86_64-pc-windows-msvc": "win32-x64-msvc",
};

const baseName = nodePkg.name;
const packages = [
  baseName,
  ...nodePkg.napi.targets.map((triple) => {
    const suffix = TARGET_SUFFIX[triple];
    if (!suffix) throw new Error(`Unknown target triple in package.json: ${triple}`);
    return `${baseName}-${suffix}`;
  }),
];

function npmExists(pkg) {
  try {
    execFileSync("npm", ["view", pkg, "version"], { stdio: "pipe" });
    return true;
  } catch {
    return false;
  }
}

if (!dryRun) {
  try {
    const user = execFileSync("npm", ["whoami"], { encoding: "utf8" }).trim();
    console.log(`Logged in to npm as: ${user}\n`);
  } catch {
    console.error("Not logged in to npm. Run `npm login` first, then re-run this script.");
    process.exit(1);
  }
}

const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), "jsonlscan-claim-"));
try {
  for (const pkg of packages) {
    if (npmExists(pkg)) {
      console.log(`✓ ${pkg} already exists on npm — skipping`);
      continue;
    }

    if (dryRun) {
      console.log(`[dry-run] would claim ${pkg}@0.0.0-placeholder`);
      continue;
    }

    const dir = path.join(tmpRoot, pkg.replace(/[^a-zA-Z0-9_-]/g, "_"));
    fs.mkdirSync(dir, { recursive: true });
    fs.writeFileSync(
      path.join(dir, "package.json"),
      JSON.stringify(
        {
          name: pkg,
          version: "0.0.0-placeholder",
          description: nodePkg.description,
          license: nodePkg.license,
          author: nodePkg.author,
          repository: nodePkg.repository,
          publishConfig: { access: "public" },
        },
        null,
        2,
      ) + "\n",
    );
    fs.writeFileSync(
      path.join(dir, "README.md"),
      `# ${pkg}\n\nPlaceholder package reserving the name before the first CI release.\n`,
    );

    console.log(`Publishing placeholder for ${pkg}...`);
    execFileSync("npm", ["publish", "--access", "public", "--tag", "placeholder"], {
      cwd: dir,
      stdio: "inherit",
    });
  }
} finally {
  fs.rmSync(tmpRoot, { recursive: true, force: true });
}

console.log(`
Next: add GitHub Actions Trusted Publishing on each package:
  Owner:      phil65
  Repository: jsonlscan
  Workflow:   release_napi.yml
  Environment: (leave empty)
`);
for (const pkg of packages) {
  console.log(`  https://www.npmjs.com/package/${pkg}/access`);
}
