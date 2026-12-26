// Isolated real WAL contention. --full runs the 1,294-image / 90 s case.
// --control uses the same volume without the lock. --phases additionally
// targets the short ready and batch commit windows with a local SQLite reader.
import assert from "node:assert/strict";
import { mkdtemp, mkdir, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { setTimeout as sleep } from "node:timers/promises";
import {
  client,
  fixture,
  importFile,
  password,
  server,
} from "../support/api.mjs";

const full = process.argv.includes("--full");
const control = process.argv.includes("--control");
const phases = process.argv.includes("--phases");
const count = full || control ? 1294 : phases ? 194 : 98;
const root = await mkdtemp(join(tmpdir(), "yo-writes-"));
Object.assign(process.env, {
  YOCHACHA_FPK: "1",
  TRIM_APPDEST: root,
  TRIM_API_TOKEN: "",
  TRIM_DATA_ACCESSIBLE_PATHS: root,
});
const s = await server(0);
let db;
async function until(read, ready, ms = 120000) {
  const end = Date.now() + ms;
  while (true) {
    const v = await read();
    if (ready(v)) return v;
    assert(Date.now() < end, JSON.stringify(v));
    await sleep(15);
  }
}
try {
  const a = client(s.base),
    u = { username: "admin", password: password() };
  await a("setup", { ...u, locale: "zh-CN", encrypted: false });
  await a("sessions", u);
  const workers = (n) =>
    a(
      "admin/settings",
      { encrypted: false, hours: 24, performance: "custom", workers: n },
      "PATCH",
    );
  await workers(full || control ? 4 : 1);
  const file = fixture(),
    dir = join(root, "album");
  await mkdir(dir);
  for (let i = 0; i < count; i++) await writeFile(join(dir, i + ".png"), file);
  const empty = await a("creators", { name: "empty" });
  const exclusive = await importFile(a, file, "foo.png", "new:other");
  const [other] = (await a("collections")).items;
  const cid = "collections/" + other.id;
  const shared = await importFile(a, file, "shared.png", "");
  await a(
    cid + "/items",
    { items: [exclusive, shared], revision: (await a(cid)).revision },
    "PUT",
  );
  const retained =
    "collections/" + (await a("collections", { title: "retained" })).id;
  await a(retained + "/items", { items: [shared], revision: 0 }, "PUT");
  await a(
    retained,
    {
      title: "retained",
      cover: shared,
      revision: (await a(retained)).revision,
    },
    "PATCH",
  );
  const revision = (await a(cid)).revision;
  const source = (await a("fnos/roots")).items[0].source;
  const scan = await a("fnos/scans", { items: [{ ...source, path: "album" }] });
  const started = Date.now();
  const task = await a("fnos/imports", {
    scan: scan.id,
    request: password(),
    order: Array.from({ length: scan.total }, (_, i) => i),
    processing: { image: { format: "webp" } },
    destinations: [{ folder: "album", group: "new:album" }],
  });
  db = new DatabaseSync(join(s.data, "library.sqlite"));
  db.exec("PRAGMA busy_timeout=3000");
  const status = async () =>
    (await a("fnos/imports")).items.find((t) => t.id === task.id);
  const rows = (sql) => db.prepare(sql).all();
  const value = (sql) => Object.values(rows(sql)[0])[0];
  if (phases) {
    const sample = db.prepare(
      "SELECT (SELECT count(*) FROM staging) staged,(SELECT count(*) FROM fnos_ready) ready,(SELECT sum(submitted) FROM fnos_items) sent",
    );
    // One worker, two files per fixture. Recheck *under* the external
    // writer lock in case a state transition won the race.
    for (const [field, n] of [
      ["staged", 2],
      ["ready", 32],
    ]) {
      const end = Date.now() + 30000;
      for (;;) {
        const snap = sample.get();
        if (snap[field] === n) {
          db.exec("BEGIN IMMEDIATE");
          if (sample.get()[field] === n) break;
          db.exec("ROLLBACK");
        }
        assert(snap.sent < count && Date.now() < end, "missed " + field);
        if (field === "ready" && snap.ready < 31) await sleep(10);
      }
      const stopped = await until(status, (t) => !!t.databaseWaitSince, 5000);
      assert.equal(stopped.state, "running");
      db.exec("ROLLBACK");
      await until(status, (t) => !t.databaseWaitSince, 5000);
    }
  }
  await until(status, (t) => t.submitted >= 32);
  const manual = Date.now();
  await Promise.all([
    a(cid + "?deleteExclusiveAtRevision=" + revision, undefined, "DELETE"),
    a("studios", { name: "studio" }),
    a("creators/" + empty.id + "?revision=0", undefined, "DELETE"),
  ]);
  console.log("manual writes (ms)", Date.now() - manual);
  await a("assets/" + exclusive + "/playback", undefined, "GET", 404);
  await a("assets/" + shared + "/playback");
  assert.equal((await a(retained)).cover, shared);
  const album = (await a("collections")).items.find((x) => x.title === "album");
  const current = "collections/" + album.id;
  await a(
    current + "?deleteExclusiveAtRevision=" + (await a(current)).revision,
    undefined,
    "DELETE",
    409,
  );
  if (full || control) {
    await until(status, (t) => t.submitted >= 896);
    await workers(1);
  }
  if (full) {
    // Intercept the transition after ready #18 in batch 31. No user files
    // or database rows are modified to synthesize the snapshot.
    const sample = db.prepare(
      "SELECT (SELECT sum(submitted) FROM fnos_items) submitted,(SELECT count(*) FROM fnos_ready) ready",
    );
    const end = Date.now() + 60000;
    for (;;) {
      const { submitted, ready } = sample.get();
      if (submitted === 960 && ready === 18) break;
      assert(
        submitted < 960 || (submitted === 960 && ready < 18),
        "missed snapshot",
      );
      assert(Date.now() < end);
      await sleep(1);
    }
  }
  let ready = [];
  if (!control) {
    db.exec("BEGIN IMMEDIATE");
    const locked = Date.now();
    const held = await until(status, (t) => !!t.databaseWaitSince, 10000);
    assert.equal(held.state, "running");
    assert.equal(held.error, null);
    ready = rows(
      "SELECT d.asset,v.id FROM fnos_ready d JOIN variants v ON v.asset=d.asset WHERE v.purpose='candidate'",
    );
    console.log("waiting", held.submitted, ready.length, held.progress.pending);
    if (full) {
      assert.deepEqual(
        [held.submitted, ready.length, held.progress.pending],
        [960, 18, 316],
      );
      const timeout = await a("studios", { name: "timeout" }, "POST", 503);
      assert.equal(timeout.code, "write_timeout");
      assert(Date.now() - locked >= 9900);
      await sleep(Math.max(0, 65000 - (Date.now() - locked)));
      const still = await status();
      assert.equal(still.databaseWaitSince, held.databaseWaitSince);
      assert.deepEqual(still.progress, held.progress);
      assert.equal((await a("admin/resources")).busy, 0);
      console.log("still waiting after 65s, codec slots released");
      await sleep(Math.max(0, 90000 - (Date.now() - locked)));
    }
    const saving = a("studios", { name: "during" });
    await sleep(300);
    db.exec("ROLLBACK");
    await saving;
  }
  const done = await until(status, (t) => t.state !== "running");
  console.log("total elapsed (ms)", Date.now() - started);
  assert.equal(done.state, "done", JSON.stringify(done));
  assert.equal(done.databaseWaitSince, undefined);
  assert.equal(done.submitted, count);
  assert.equal(done.progress.completed, count);
  assert.equal(
    value("SELECT count(*) FROM variants WHERE purpose='main'"),
    count + 1,
  );
  assert.equal(value("SELECT count(*) FROM staging"), 0);
  const final = rows(
    "SELECT f.asset,v.id,i.position FROM fnos_items f JOIN variants v USING(asset) JOIN collection_items i ON i.asset=f.asset WHERE v.purpose='main' ORDER BY f.ordinal",
  );
  assert.equal(final.length, count);
  assert(final.every((x, i) => x.position === i));
  for (const r of ready)
    assert(final.some((x) => r.asset === x.asset && r.id === x.id));
  assert.deepEqual(
    (await a("studios")).items.map((t) => t.name).sort(),
    control ? ["studio"] : ["during", "studio"],
  );
  console.log(
    "PASS",
    count,
    "images, manual writes, protected target, recovery, ordering and reuse",
  );
  if (!full && !control && !phases) {
    // Independent HTTP requests share the lock but have their own 10s
    // deadlines. No queued statement may run after a timeout response.
    const edit = await a("creators", { name: "keep name" });
    const keep = await a("studios", { name: "keep studio" });
    const untouch = await a("collections", { title: "keep album" });
    const collectionPath = "collections/" + untouch.id;
    const rev = (await a(collectionPath)).revision;
    db.exec("BEGIN IMMEDIATE");
    const begin = Date.now();
    const results = await Promise.all([
      a("creators", { name: "too late" }, "POST", 503),
      a("creators/" + edit.id, { name: "edited", revision: 0 }, "PATCH", 503),
      a("studios/" + keep.id + "?revision=0", undefined, "DELETE", 503),
      a(
        collectionPath + "?deleteExclusiveAtRevision=" + rev,
        undefined,
        "DELETE",
        503,
      ),
    ]);
    const elapsed = Date.now() - begin;
    assert(elapsed >= 9900 && elapsed < 11500, "deadline " + elapsed);
    for (const result of results) assert.equal(result.code, "write_timeout");
    db.exec("ROLLBACK");
    await a("studios", { name: "after timeout" });
    assert.deepEqual(
      (await a("creators")).items.map((x) => x.name),
      ["keep name"],
    );
    assert((await a("studios")).items.some((x) => x.id === keep.id));
    assert.equal((await a(collectionPath)).revision, rev);
    console.log("PASS four deadlines (ms)", elapsed);
    // A second task spans two destinations. Only the first asset belongs
    // to the first album, so later batches must not keep it locked.
    const nextScan = await a("fnos/scans", {
      items: [{ ...source, path: "album" }],
    });
    const next = await a("fnos/imports", {
      scan: nextScan.id,
      request: password(),
      order: Array.from({ length: nextScan.total }, (_, i) => i),
      processing: { image: { format: "webp" } },
      destinations: [
        { index: 0, folder: "album", group: "new:first" },
        { folder: "album", group: "new:remaining" },
      ],
    });
    const path = "fnos/imports/" + next.id;
    const get = async () =>
      (await a("fnos/imports")).items.find((x) => x.id === next.id);
    const stopDuringWait = async (action) => {
      db.exec("BEGIN IMMEDIATE");
      await until(get, (t) => !!t.databaseWaitSince, 10000);
      const pending = action();
      await sleep(120);
      db.exec("ROLLBACK");
      await pending;
    };
    await until(get, (t) => t.submitted >= 32);
    await stopDuringWait(() => a(path + "/pause", {}));
    const paused = await get();
    assert.equal(paused.state, "paused");
    assert.equal(paused.databaseWaitSince, undefined);
    await sleep(600);
    assert.deepEqual((await get()).progress, paused.progress);
    const albums = (await a("collections")).items;
    for (const title of ["remaining", "first"]) {
      const path = "collections/" + albums.find((t) => t.title === title).id;
      await a(
        path + "?deleteExclusiveAtRevision=" + (await a(path)).revision,
        undefined,
        "DELETE",
        title === "first" ? 200 : 409,
      );
    }
    await a(path + "/authorize", {});
    await stopDuringWait(() => a("vault/lock", {}));
    await a("sessions", u);
    await until(get, (t) => t.state === "waiting");
    await a(path + "/authorize", {});
    await stopDuringWait(() => a(path, undefined, "DELETE"));
    await sleep(650);
    assert.equal((await get()).state, "cancelled");
    assert.equal(value("SELECT count(*) FROM fnos_items WHERE submitted=0"), 0);
    assert.equal(value("SELECT count(*) FROM staging"), 0);
    console.log(
      "PASS busy pause, independent destination, lock, authorize and cancel",
    );
  }
} finally {
  db?.close();
  await s.close();
  await rm(root, { recursive: true, force: true });
}
