import assert from "node:assert/strict";
import { test } from "node:test";

import worker, { handleRequest } from "../src/index.js";

const YEAR_SECONDS = 365 * 24 * 60 * 60;

const ALPHA_CREDENTIAL = "a".repeat(64);
const BETA_CREDENTIAL = "b".repeat(64);

class MemoryStore {
  constructor() {
    this.players = new Map();
    this.clock = 0;
    this.runs = [];
  }

  async register(key, username, credentialHash) {
    const existing = this.players.get(key);
    if (existing) {
      return existing.credentialHash === credentialHash;
    }
    this.players.set(key, {
      key,
      username,
      credentialHash,
      score: 0,
      achievedAt: null,
    });
    return true;
  }

  async updateScore(key, credentialHash, score) {
    const player = this.players.get(key);
    if (!player || player.credentialHash !== credentialHash) {
      return false;
    }
    if (score > player.score) {
      player.score = score;
      player.achievedAt = ++this.clock;
    }
    return true;
  }

  async recordRun(key, credentialHash, run, country) {
    const player = this.players.get(key);
    if (!player || player.credentialHash !== credentialHash) {
      return false;
    }
    if (!this.runs.some((stored) => stored.key === key && stored.run.id === run.id)) {
      this.runs.push({ key, run, country });
    }
    return true;
  }

  ranked() {
    return [...this.players.values()]
      .filter((player) => player.score > 0)
      .sort(
        (left, right) =>
          right.score - left.score ||
          left.achievedAt - right.achievedAt ||
          left.key.localeCompare(right.key),
      )
      .map((player, index) => ({ ...player, rank: index + 1 }));
  }

  async leaderboard() {
    return this.ranked()
      .slice(0, 10)
      .map(({ rank, username, score }) => ({ rank, username, score }));
  }

  async snapshot(key) {
    const stored = this.players.get(key);
    const ranked = this.ranked().find((player) => player.key === key);
    return {
      player: {
        username: stored.username,
        score: stored.score,
        rank: ranked?.rank ?? null,
      },
      leaderboard: await this.leaderboard(),
    };
  }
}

function request(path, { method = "GET", body, credential, headers: extra } = {}) {
  const headers = { ...extra };
  if (body !== undefined) {
    headers["content-type"] = "application/json";
  }
  if (credential) {
    headers.authorization = `Bearer ${credential}`;
  }
  return new Request(`https://leaderboard.example${path}`, {
    method,
    headers,
    body: body === undefined ? undefined : JSON.stringify(body),
  });
}

async function json(response) {
  return { status: response.status, body: await response.json() };
}

async function register(store, username, credential = ALPHA_CREDENTIAL) {
  return json(
    await handleRequest(
      request("/v1/players", {
        method: "POST",
        body: { username, credential },
      }),
      store,
    ),
  );
}

async function submit(store, username, score, credential = ALPHA_CREDENTIAL) {
  return json(
    await handleRequest(
      request(`/v1/players/${username}/score`, {
        method: "PUT",
        body: { score },
        credential,
      }),
      store,
    ),
  );
}

function sampleRun(overrides = {}) {
  return {
    id: "1".repeat(32),
    session_id: "2".repeat(32),
    started_at: 1_765_000_000,
    duration_ms: 4_250,
    score: 3,
    ending: "died",
    flaps: [
      [12, "space"],
      [40, "click"],
      [71, "w"],
    ],
    version: "1.4.0",
    os: "macos",
    ...overrides,
  };
}

async function sendRun(
  store,
  username,
  run,
  { credential = ALPHA_CREDENTIAL, cf, headers } = {},
) {
  const runRequest = request(`/v1/players/${username}/runs`, {
    method: "POST",
    body: run,
    credential,
    headers,
  });
  if (cf !== undefined) {
    // Cloudflare attaches this to every request it forwards to the Worker.
    Object.defineProperty(runRequest, "cf", { value: cf });
  }
  return json(await handleRequest(runRequest, store));
}

test("health and empty leaderboard are public", async () => {
  const store = new MemoryStore();
  assert.deepEqual(
    await json(await handleRequest(request("/health"), store)),
    { status: 200, body: { ok: true } },
  );
  assert.deepEqual(
    await json(await handleRequest(request("/v1/leaderboard"), store)),
    { status: 200, body: { leaderboard: [] } },
  );
});

test("registration is idempotent for one installation and claims case-insensitively", async () => {
  const store = new MemoryStore();
  assert.equal((await register(store, "BirdOne")).status, 200);
  assert.equal((await register(store, "BirdOne")).status, 200);

  const conflict = await register(store, "birdone", BETA_CREDENTIAL);
  assert.equal(conflict.status, 409);
  assert.match(conflict.body.error, /already claimed/);
});

test("score submission authenticates, only raises the best, and returns ranks", async () => {
  const store = new MemoryStore();
  await register(store, "Alpha", ALPHA_CREDENTIAL);
  await register(store, "Beta", BETA_CREDENTIAL);

  const unauthorized = await submit(store, "Alpha", 99, BETA_CREDENTIAL);
  assert.equal(unauthorized.status, 401);

  assert.equal((await submit(store, "Alpha", 12, ALPHA_CREDENTIAL)).status, 200);
  const beta = await submit(store, "Beta", 20, BETA_CREDENTIAL);
  assert.equal(beta.body.player.rank, 1);
  assert.deepEqual(beta.body.leaderboard, [
    { rank: 1, username: "Beta", score: 20 },
    { rank: 2, username: "Alpha", score: 12 },
  ]);

  const lowerScore = await submit(store, "Alpha", 3, ALPHA_CREDENTIAL);
  assert.equal(lowerScore.body.player.score, 12);
});

test("players outside the top ten still receive their global rank", async () => {
  const store = new MemoryStore();
  let lastResponse;
  for (let index = 0; index < 11; index += 1) {
    const username = `Bird${String(index).padStart(2, "0")}`;
    await register(store, username);
    lastResponse = await submit(store, username, 100 - index);
  }

  assert.equal(lastResponse.body.player.rank, 11);
  assert.equal(lastResponse.body.leaderboard.length, 10);
  assert.equal(lastResponse.body.leaderboard[0].username, "Bird00");
  assert.equal(lastResponse.body.leaderboard[9].username, "Bird09");
});

test("invalid names, credentials, JSON, and scores are rejected", async () => {
  const store = new MemoryStore();
  assert.equal((await register(store, "no spaces")).status, 400);
  assert.equal((await register(store, "Bird", "short")).status, 400);

  const malformed = await handleRequest(
    new Request("https://leaderboard.example/v1/players", {
      method: "POST",
      body: "{",
    }),
    store,
  );
  assert.equal(malformed.status, 400);

  const nullBody = await handleRequest(
    request("/v1/players", { method: "POST", body: null }),
    store,
  );
  assert.equal(nullBody.status, 400);

  const oversized = await handleRequest(
    request("/v1/players", {
      method: "POST",
      body: { padding: "x".repeat(5_000) },
    }),
    store,
  );
  assert.equal(oversized.status, 413);

  await register(store, "Bird");
  for (const score of [-1, 1.5, 4_294_967_296, "10"]) {
    assert.equal((await submit(store, "Bird", score)).status, 400);
  }
});

test("unknown routes return JSON 404 responses", async () => {
  const response = await json(
    await handleRequest(request("/not-a-route"), new MemoryStore()),
  );
  assert.equal(response.status, 404);
  assert.equal(response.body.error, "Not found.");
});

test("runs need the player's own credential", async () => {
  const store = new MemoryStore();
  await register(store, "Alpha", ALPHA_CREDENTIAL);
  await register(store, "Beta", BETA_CREDENTIAL);

  for (const credential of [null, BETA_CREDENTIAL]) {
    const rejected = await sendRun(store, "Alpha", sampleRun(), { credential });
    assert.equal(rejected.status, 401, `credential ${credential}`);
  }
  const unknown = await sendRun(store, "Ghost", sampleRun());
  assert.equal(unknown.status, 401);
  assert.deepEqual(store.runs, []);
});

test("a run is stored with the country Cloudflare reports, never the IP address", async () => {
  const store = new MemoryStore();
  await register(store, "Alpha");

  const stored = await sendRun(store, "Alpha", sampleRun(), {
    cf: { country: "RS", city: "Belgrade" },
    headers: { "cf-connecting-ip": "203.0.113.7" },
  });
  assert.deepEqual(stored, { status: 200, body: { ok: true } });
  assert.deepEqual(store.runs, [
    {
      key: "alpha",
      run: {
        id: "1".repeat(32),
        sessionId: "2".repeat(32),
        startedAt: 1_765_000_000,
        durationMs: 4_250,
        score: 3,
        ending: "died",
        flaps: [
          [12, "space"],
          [40, "click"],
          [71, "w"],
        ],
        version: "1.4.0",
        os: "macos",
      },
      country: "RS",
    },
  ]);
  assert.doesNotMatch(JSON.stringify(store.runs), /203\.0\.113\.7/);
});

test("a run without a usable country is stored without one", async () => {
  const store = new MemoryStore();
  await register(store, "Alpha");

  await sendRun(store, "Alpha", sampleRun({ id: "a".repeat(32) }));
  await sendRun(store, "Alpha", sampleRun({ id: "b".repeat(32) }), {
    cf: { country: "Serbia" },
  });
  assert.deepEqual(
    store.runs.map((stored) => stored.country),
    [null, null],
  );
});

test("a retried run is stored once", async () => {
  const store = new MemoryStore();
  await register(store, "Alpha");

  for (let attempt = 0; attempt < 2; attempt += 1) {
    assert.equal((await sendRun(store, "Alpha", sampleRun())).status, 200);
  }
  assert.equal(store.runs.length, 1);
});

test("invalid runs are rejected", async () => {
  const store = new MemoryStore();
  await register(store, "Alpha");

  for (const overrides of [
    { id: "short" },
    { id: "A".repeat(32) },
    { session_id: undefined },
    { started_at: -1 },
    { started_at: "1765000000" },
    { duration_ms: 1.5 },
    { duration_ms: 24 * 60 * 60 * 1000 + 1 },
    { score: -1 },
    { score: 4_294_967_296 },
    { ending: "won" },
    { flaps: "space" },
    { flaps: [[12, "enter"]] },
    { flaps: [[-1, "space"]] },
    { flaps: [[12]] },
    { flaps: Array.from({ length: 10_001 }, (_, tick) => [tick, "space"]) },
    { version: "" },
    { version: "1.4.0; DROP TABLE runs" },
    { os: "Mac OS" },
  ]) {
    const response = await sendRun(store, "Alpha", sampleRun(overrides));
    assert.equal(response.status, 400, JSON.stringify(overrides).slice(0, 80));
  }
  assert.deepEqual(store.runs, []);
});

test("a long run fits, but run uploads are still capped", async () => {
  const store = new MemoryStore();
  await register(store, "Alpha");

  const longest = sampleRun({
    flaps: Array.from({ length: 10_000 }, (_, index) => [
      100_000 + index * 25,
      "click",
    ]),
  });
  assert.equal((await sendRun(store, "Alpha", longest)).status, 200);

  const oversized = await sendRun(
    store,
    "Alpha",
    sampleRun({ id: "c".repeat(32), padding: "x".repeat(256 * 1024) }),
  );
  assert.equal(oversized.status, 413);
});

test("nothing public reads runs back", async () => {
  const store = new MemoryStore();
  await register(store, "Alpha");
  await sendRun(store, "Alpha", sampleRun());

  for (const method of ["GET", "PUT", "DELETE"]) {
    const response = await handleRequest(
      request("/v1/players/Alpha/runs", { method, credential: ALPHA_CREDENTIAL }),
      store,
    );
    assert.equal(response.status, 404, method);
  }
});

test("the daily schedule deletes runs received more than a year ago", async () => {
  const statements = [];
  const database = {
    prepare(sql) {
      return {
        bind: (...values) => ({
          run: async () => statements.push({ sql, values }),
        }),
      };
    },
  };
  const pending = [];
  const scheduledTime = Date.UTC(2026, 11, 8, 3, 17);

  await worker.scheduled(
    { scheduledTime },
    { DB: database },
    { waitUntil: (promise) => pending.push(promise) },
  );
  await Promise.all(pending);

  assert.equal(statements.length, 1);
  assert.match(statements[0].sql, /DELETE FROM runs\s+WHERE received_at < \?1/);
  assert.deepEqual(statements[0].values, [
    scheduledTime / 1000 - YEAR_SECONDS,
  ]);
});

test("the main module only has exports the Workers runtime accepts", async () => {
  // workerd treats every named export as an entrypoint and refuses to start
  // when one isn't a function or class, which `wrangler deploy --dry-run`
  // doesn't catch.
  const exports = await import("../src/index.js");
  for (const [name, value] of Object.entries(exports)) {
    if (name !== "default") {
      assert.equal(typeof value, "function", `export ${name}`);
    }
  }
});
