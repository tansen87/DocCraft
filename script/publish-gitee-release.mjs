#!/usr/bin/env node
// Publish the built Windows release to Gitee (docs/design/00025).
//
// Runs after tauri-action on tag pushes. Uses the Gitee OpenAPI v5 with a
// personal access token supplied through the GITEE_TOKEN environment variable
// (GitHub Actions secret) - the token is never stored in the repository.
// Skipped silently when GITEE_TOKEN is not configured (forks / local runs).
//
// Uploads:
//   - DocCraft_<version>_x64-setup.exe
//   - DocCraft_<version>_x64-setup.exe.sig
//   - latest.json (tauri updater manifest pointing at the Gitee asset URL)

import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";

const OWNER = "tansen87";
const REPO = "DocCraft";
const API = `https://gitee.com/api/v5/repos/${OWNER}/${REPO}`;

const token = (process.env.GITEE_TOKEN ?? "").trim();
const tag = (process.env.TAG ?? "").trim();
const version = (process.env.VERSION ?? "").trim();
const body = process.env.RELEASE_BODY ?? "";

if (!token) {
  console.log("GITEE_TOKEN is not configured - skipping Gitee release");
  process.exit(0);
}
if (!tag || !version) {
  console.error("TAG and VERSION environment variables are required");
  process.exit(1);
}

// BUNDLE_DIR override lets the script publish already-built artifacts from a
// local folder (same layout / file names as the tauri bundle output).
const bundleDir =
  process.env.BUNDLE_DIR ||
  join("src-tauri", "target", "release", "bundle", "nsis");
const exeName = `DocCraft_${version}_x64-setup.exe`;
const exePath = join(bundleDir, exeName);
const sigPath = `${exePath}.sig`;

for (const file of [exePath, sigPath]) {
  if (!existsSync(file)) {
    console.error(`Missing release artifact: ${file}`);
    process.exit(1);
  }
}

const signature = readFileSync(sigPath, "utf8").trim();
const downloadUrl = `https://gitee.com/${OWNER}/${REPO}/releases/download/${tag}/${exeName}`;
const manifest = {
  version,
  notes: body,
  pub_date: new Date().toISOString(),
  platforms: {
    "windows-x86_64": { signature, url: downloadUrl },
    "windows-x86_64-nsis": { signature, url: downloadUrl },
  },
};

/** Fetch with the token appended as a query parameter (never logged). */
async function apiFetch(path, init = {}) {
  const sep = path.includes("?") ? "&" : "?";
  const url = `${API}${path}${sep}access_token=${encodeURIComponent(token)}`;
  return fetch(url, init);
}

async function readError(res) {
  const text = await res.text().catch(() => "");
  return `HTTP ${res.status}${text ? `: ${text.slice(0, 300)}` : ""}`;
}

// 1) Find or create the release for this tag.
let release = null;
const lookup = await apiFetch(`/releases/tags/${encodeURIComponent(tag)}`);
if (lookup.ok) {
  // Gitee answers 200 with a JSON `null` body when the tag has no release.
  release = await lookup.json().catch(() => null);
}
if (release && release.id) {
  console.log(`Gitee release ${tag} already exists (id ${release.id})`);
} else if (lookup.ok || lookup.status === 404) {
  const created = await apiFetch("/releases", {
    method: "POST",
    headers: { "Content-Type": "application/json", Accept: "application/json" },
    body: JSON.stringify({
      tag_name: tag,
      target_commitish: tag,
      name: `DocCraft ${tag}`,
      body,
      prerelease: false,
    }),
  });
  if (!created.ok) {
    console.error(`Creating Gitee release failed: ${await readError(created)}`);
    process.exit(1);
  }
  release = await created.json();
  console.log(`Created Gitee release ${tag} (id ${release.id})`);
} else {
  console.error(`Looking up Gitee release failed: ${await readError(lookup)}`);
  process.exit(1);
}

const existing = new Set(
  (release.assets ?? []).map((asset) => asset.name ?? ""),
);

async function upload(filename, data, type) {
  if (existing.has(filename)) {
    console.log(`Skipping existing Gitee asset ${filename}`);
    return;
  }
  const form = new FormData();
  const blob =
    data instanceof Blob ? data : new Blob([data], { type: type ?? "application/octet-stream" });
  form.append("file", blob, filename);
  const res = await apiFetch(`/releases/${release.id}/attach_files`, {
    method: "POST",
    body: form,
  });
  if (!res.ok) {
    console.error(`Uploading ${filename} failed: ${await readError(res)}`);
    process.exit(1);
  }
  console.log(`Uploaded ${filename}`);
}

// 2) Upload installer, signature and updater manifest.
await upload(exeName, readFileSync(exePath));
await upload(`${exeName}.sig`, readFileSync(sigPath));
await upload(
  "latest.json",
  JSON.stringify(manifest, null, 2),
  "application/json",
);
console.log(`Gitee release ${tag} is published`);