#!/usr/bin/env node
// Publish a DocCraft Windows release to Gitee (docs/design/00025).
//
// Two modes:
//   1. Build mode (release.yml, after tauri-action): reads the just-built
//      installer + .sig from BUNDLE_DIR (default: src-tauri bundle output) and
//      the release notes from RELEASE_BODY.
//   2. GitHub-release mode (FETCH_FROM_GITHUB=1, release-published sync):
//      downloads the installer, .sig and notes from the published GitHub
//      release for TAG, then publishes those same bytes to Gitee.
//
// The Gitee token is read from GITEE_TOKEN (GitHub Actions secret) and is never
// stored in the repository or logged. When GITEE_TOKEN is not configured the
// script skips silently (forks / local runs).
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
const GITHUB_API = `https://api.github.com/repos/${OWNER}/${REPO}`;

const token = (process.env.GITEE_TOKEN ?? "").trim();
const tag = (process.env.TAG ?? "").trim();
const fetchFromGithub = process.env.FETCH_FROM_GITHUB === "1";

if (!token) {
  console.log("GITEE_TOKEN is not configured - skipping Gitee release");
  process.exit(0);
}
if (!tag) {
  console.error("TAG environment variable is required");
  process.exit(1);
}

let version = (process.env.VERSION ?? "").trim();
let body = process.env.RELEASE_BODY ?? "";
let exeName = "";
let exeBuffer;
let sigText = "";

if (fetchFromGithub) {
  // Mode 2: mirror a published GitHub release (also used to backfill Gitee).
  const ghToken = (process.env.GITHUB_TOKEN ?? "").trim();
  const headers = {
    Accept: "application/vnd.github+json",
    "User-Agent": "DocCraft-Release",
    ...(ghToken ? { Authorization: `Bearer ${ghToken}` } : {}),
  };
  const releaseRes = await fetch(
    `${GITHUB_API}/releases/tags/${encodeURIComponent(tag)}`,
    { headers },
  );
  if (!releaseRes.ok) {
    console.error(
      `Fetching GitHub release ${tag} failed: HTTP ${releaseRes.status}`,
    );
    process.exit(1);
  }
  const release = await releaseRes.json();
  if (release.draft) {
    console.log(`GitHub release ${tag} is still a draft - nothing to sync`);
    process.exit(0);
  }
  version = version || String(release.tag_name ?? tag).replace(/^v/i, "");
  body = body || release.body || "";
  const assets = release.assets ?? [];
  const exeAsset =
    assets.find((a) => /\.exe$/i.test(a.name) && /setup/i.test(a.name)) ??
    assets.find((a) => /\.exe$/i.test(a.name));
  const sigAsset = exeAsset
    ? assets.find((a) => a.name === `${exeAsset.name}.sig`)
    : null;
  if (!exeAsset || !sigAsset) {
    console.error(
      `GitHub release ${tag} has no installer/.sig assets (found: ${assets
        .map((a) => a.name)
        .join(", ")})`,
    );
    process.exit(1);
  }
  exeName = exeAsset.name;
  const downloadAsset = async (asset) => {
    const res = await fetch(asset.url, {
      headers: {
        ...headers,
        Accept: "application/octet-stream",
      },
    });
    if (!res.ok) {
      throw new Error(`HTTP ${res.status} downloading ${asset.name}`);
    }
    return Buffer.from(await res.arrayBuffer());
  };
  exeBuffer = await downloadAsset(exeAsset);
  sigText = (await downloadAsset(sigAsset)).toString("utf8").trim();
} else {
  // Mode 1: read local build artifacts.
  if (!version) {
    console.error("VERSION environment variable is required");
    process.exit(1);
  }
  // BUNDLE_DIR override lets the script publish already-built artifacts from a
  // local folder (same layout / file names as the tauri bundle output).
  const bundleDir =
    process.env.BUNDLE_DIR ||
    join("src-tauri", "target", "release", "bundle", "nsis");
  exeName = `DocCraft_${version}_x64-setup.exe`;
  const exePath = join(bundleDir, exeName);
  const sigPath = `${exePath}.sig`;
  for (const file of [exePath, sigPath]) {
    if (!existsSync(file)) {
      console.error(`Missing release artifact: ${file}`);
      process.exit(1);
    }
  }
  exeBuffer = readFileSync(exePath);
  sigText = readFileSync(sigPath, "utf8").trim();
}

const downloadUrl = `https://gitee.com/${OWNER}/${REPO}/releases/download/${tag}/${exeName}`;
const manifest = {
  version,
  notes: body,
  pub_date: new Date().toISOString(),
  platforms: {
    "windows-x86_64": { signature: sigText, url: downloadUrl },
    "windows-x86_64-nsis": { signature: sigText, url: downloadUrl },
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
  // Build the multipart body ourselves and send a Buffer with an explicit
  // Content-Length: Node 20's fetch/FormData streams the upload chunked and
  // Gitee's attach endpoint never answers that from CI runners (5-minute
  // headers timeout). A fixed-length body works reliably.
  const boundary = `----DocCraft${Date.now().toString(16)}${Math.random()
    .toString(16)
    .slice(2)}`;
  const payload = Buffer.isBuffer(data)
    ? data
    : Buffer.from(typeof data === "string" ? data : String(data), "utf8");
  const contentType = type ?? "application/octet-stream";
  const head = Buffer.from(
    `--${boundary}\r\n` +
      `Content-Disposition: form-data; name="file"; filename="${filename}"\r\n` +
      `Content-Type: ${contentType}\r\n\r\n`,
    "utf8",
  );
  const tail = Buffer.from(`\r\n--${boundary}--\r\n`, "utf8");
  const body = Buffer.concat([head, payload, tail]);
  const res = await apiFetch(`/releases/${release.id}/attach_files`, {
    method: "POST",
    headers: {
      "Content-Type": `multipart/form-data; boundary=${boundary}`,
      "Content-Length": String(body.length),
    },
    body,
    signal: AbortSignal.timeout(120_000),
  });
  if (!res.ok) {
    console.error(`Uploading ${filename} failed: ${await readError(res)}`);
    process.exit(1);
  }
  console.log(`Uploaded ${filename}`);
}

// 2) Upload installer, signature and updater manifest.
await upload(exeName, exeBuffer);
await upload(`${exeName}.sig`, sigText);
await upload("latest.json", JSON.stringify(manifest, null, 2), "application/json");
console.log(`Gitee release ${tag} is published`);