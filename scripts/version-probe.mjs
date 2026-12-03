// Probes whether the upstream connection lifetime depends on the client version
// the plugin declares. The plugin sends x-cursor-client-version from the
// clientVersion setting, so this experiment stays inside what the plugin itself
// controls: same host, same account, same prompt, only the declared version
// changes. Continuations are disabled so the number measured is the lifetime of
// one upstream connection, not the length of a repaired stream.
import fs from "node:fs";
import os from "node:os";

const HOST = process.env.AGENT2API_HOST || "http://127.0.0.1:3065";
const MODEL = process.env.HALO_CURSOR_VERSION_MODEL || "cursor/auto";
const TIMEOUT_MS = Number(process.env.HALO_CURSOR_VERSION_TIMEOUT_MS || 180000);
const VERSIONS = (process.env.HALO_CURSOR_VERSIONS || "").split(",").map((s) => s.trim()).filter(Boolean);
const RUNS = Math.max(1, Number(process.env.HALO_CURSOR_VERSION_RUNS || 2));
const PROMPT = process.env.HALO_CURSOR_VERSION_PROMPT
  || "请写一篇不少于 1500 字的中文说明，主题是 TCP 拥塞控制的历史。直接输出正文，不要先规划。";

function apiKey() {
  if (process.env.AGENT2API_API_KEY) return process.env.AGENT2API_API_KEY;
  try {
    const cfg = JSON.parse(fs.readFileSync(process.env.HOME + "/.agent2api/config.json", "utf8"));
    if (cfg.apiKey) return cfg.apiKey;
  } catch {}
  const text = fs.readFileSync(process.env.HOME + "/.dsh/.credentials.yaml", "utf8");
  const m = text.match(/AGENT2API_API_KEY:\s*"?([^"\s]+)"?/);
  if (!m) throw new Error("no AGENT2API_API_KEY");
  return m[1];
}

const KEY = apiKey();

async function json(method, route, body) {
  const res = await fetch(HOST + route, {
    method,
    headers: { authorization: "Bearer " + KEY, "content-type": "application/json" },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await res.text();
  let parsed = null;
  try { parsed = JSON.parse(text); } catch {}
  return { status: res.status, parsed, text };
}

async function settingsRow() {
  const r = await json("GET", "/api/plugins/provider-settings");
  const rows = (r.parsed && r.parsed.data && r.parsed.data.settings) || [];
  const row = rows.find((item) => item.provider === "halo-cursor");
  if (!row) throw new Error("no halo-cursor settings row");
  return row;
}

async function setSetting(key, value) {
  const row = await settingsRow();
  const r = await json("PATCH", "/api/plugins/provider-settings", {
    provider: "halo-cursor",
    revision: row.revision,
    values: { [key]: value },
  });
  if (r.status !== 200) throw new Error("PATCH " + key + " failed: " + r.status + " " + r.text.slice(0, 200));
  const after = await settingsRow();
  const applied = after.effective[key];
  if (applied !== value) throw new Error("PATCH " + key + " did not stick: wanted " + JSON.stringify(value) + " got " + JSON.stringify(applied));
  return after;
}

function sleep(ms) { return new Promise((resolve) => setTimeout(resolve, ms)); }

// Reads one streamed completion and reports how long the upstream connection
// lasted, how it ended, and whether the reply was complete.
async function once(prompt) {
  const started = Date.now();
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), TIMEOUT_MS);
  let status = 0;
  let text = "";
  let finish = null;
  let done = false;
  let diagnostics = null;
  let error = null;
  let firstTextAt = null;
  try {
    const res = await fetch(HOST + "/v1/chat/completions", {
      method: "POST",
      headers: {
        authorization: "Bearer " + KEY,
        "content-type": "application/json",
        accept: "text/event-stream",
      },
      body: JSON.stringify({ model: MODEL, stream: true, messages: [{ role: "user", content: prompt }] }),
      signal: controller.signal,
    });
    status = res.status;
    const raw = await res.text();
    for (const line of raw.split("\n")) {
      const trimmed = line.trim();
      if (!trimmed) continue;
      if (trimmed.startsWith(": halo-cursor-diagnostics ")) {
        try { diagnostics = JSON.parse(trimmed.slice(": halo-cursor-diagnostics ".length)); } catch {}
        continue;
      }
      if (!trimmed.startsWith("data: ")) continue;
      const payload = trimmed.slice(6);
      if (payload === "[DONE]") { done = true; continue; }
      let frame;
      try { frame = JSON.parse(payload); } catch { continue; }
      if (frame.error) { error = frame.error; continue; }
      for (const choice of frame.choices || []) {
        const delta = choice.delta || {};
        if (typeof delta.content === "string" && delta.content) {
          text += delta.content;
          if (firstTextAt === null) firstTextAt = Date.now() - started;
        }
        if (choice.finish_reason) finish = choice.finish_reason;
      }
    }
  } catch (err) {
    error = { message: String(err && err.message ? err.message : err) };
  } finally {
    clearTimeout(timer);
  }
  return {
    status, chars: text.length, finish, done, diagnostics, error,
    firstTextAt, ms: Date.now() - started,
  };
}

async function waitForCooldown(result) {
  if (!result.error) return 0;
  const blob = JSON.stringify(result.error);
  const m = blob.match(/"reset_at"\s*:\s*(\d{12,})/);
  if (!m) return 0;
  const wait = Math.max(0, Number(m[1]) - Date.now() + 1500);
  if (wait > 0) await sleep(wait);
  return wait;
}

async function run(version) {
  await setSetting("clientVersion", version);
  await setSetting("maxStreamContinues", 0);
  const rows = [];
  for (let index = 1; index <= RUNS; index += 1) {
    let result = await once(PROMPT);
    let cooldown = await waitForCooldown(result);
    if (cooldown > 0) {
      result = await once(PROMPT);
      result.ms = Math.max(0, result.ms - cooldown);
    }
    const record = result.diagnostics || {};
    const line = "  version " + version + " run " + index + "/" + RUNS
      + " chars=" + String(result.chars).padStart(5)
      + " attempts=" + String(record.attempts ?? "?").padStart(2)
      + " continues=" + String(record.continues ?? "?").padStart(2)
      + " end=" + String(record.endReason || "-").padEnd(15)
      + " partial=" + String(record.partial ?? "?")
      + " ms=" + String(result.ms).padStart(7);
    console.log(line);
    if (result.error) console.log("        error: " + String(result.error.message || JSON.stringify(result.error)).slice(0, 220));
    rows.push({ version, index, chars: result.chars, ms: result.ms, record });
  }
  return rows;
}

const original = await settingsRow();
const originalVersion = original.effective.clientVersion;
// The declared version the plugin ships is always part of the comparison: a probe
// that only tests other versions cannot say whether the shipped one behaves the same.
const versions = VERSIONS.length > 0
  ? VERSIONS
  : [originalVersion, '2026.11.22-e9042b2', '2026.03.18-f6873f7'];
const originalContinues = original.effective.maxStreamContinues;
console.log("host    : " + HOST);
console.log("model   : " + MODEL);
console.log("original clientVersion: " + originalVersion);
console.log("original maxStreamContinues: " + originalContinues);
console.log("runs per version: " + RUNS);

const all = [];
try {
  for (const version of versions) {
    if (version === null) continue;
    console.log("\n=== clientVersion = " + version + " ===");
    all.push(...await run(version));
  }
} finally {
  await setSetting("clientVersion", originalVersion);
  await setSetting("maxStreamContinues", originalContinues);
  console.log("\nrestored clientVersion=" + originalVersion + " maxStreamContinues=" + originalContinues);
}

const byVersion = new Map();
for (const row of all) {
  if (!byVersion.has(row.version)) byVersion.set(row.version, []);
  byVersion.get(row.version).push(row);
}
console.log("\nversion                          runs  cut  median_ms  chars_median");
for (const [version, rows] of byVersion) {
  const cuts = rows.filter((row) => (row.record.endReason || "") === "transport_cut").length;
  const sorted = rows.map((row) => row.ms).sort((a, b) => a - b);
  const chars = rows.map((row) => row.chars).sort((a, b) => a - b);
  const median = sorted[Math.floor(sorted.length / 2)] || 0;
  const medianChars = chars[Math.floor(chars.length / 2)] || 0;
  console.log(version.padEnd(32) + String(rows.length).padStart(5) + String(cuts).padStart(5)
    + String(median).padStart(11) + String(medianChars).padStart(13));
}
console.log("\nA cut near the same duration for every declared version means the lifetime is");
console.log("not a function of the client version the plugin sends.");
