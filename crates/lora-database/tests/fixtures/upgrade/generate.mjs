// Writes the databases `tests/upgrade.rs` opens, with a published release
// of @loradb/lora-node:
//
//   npm install --prefix /tmp/old @loradb/lora-node@0.36.3
//   node generate.mjs /tmp/old/node_modules/@loradb/lora-node 0.36.3
//
// It writes <version>-saved (checkpointed and closed) and <version>-killed
// (a checkpoint, further writes in the log, then SIGKILL) beside this file.
// Run it before a release that changes a file format, with the last release
// that writes the old one, and add the version to `tests/upgrade.rs`.

import { spawnSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const [, self, pkg, version, mode] = process.argv;

if (!mode) {
  for (const each of ["saved", "killed"]) {
    const dir = path.join(
      path.dirname(fileURLToPath(import.meta.url)),
      `${version}-${each}`,
    );
    fs.rmSync(dir, { recursive: true, force: true });
    fs.mkdirSync(dir);
    const child = spawnSync(process.execPath, [self, pkg, version, each], {
      stdio: "inherit",
    });
    if (each === "saved" ? child.status !== 0 : child.signal !== "SIGKILL") {
      throw new Error(`writing ${dir} failed`);
    }
    fs.rmSync(path.join(dir, "app.loradb.lock"), { force: true });
    fs.rmSync(path.join(dir, "app.loradb.wal", ".lora-wal.lock"), {
      force: true,
    });
    console.log(dir, fs.readdirSync(dir, { recursive: true }).join(" "));
  }
  process.exit(0);
}

const manifest = JSON.parse(
  fs.readFileSync(path.join(pkg, "package.json"), "utf8"),
);
const { createDatabase } = await import(
  pathToFileURL(path.join(path.resolve(pkg), manifest.main))
);
const dir = path.join(
  path.dirname(fileURLToPath(import.meta.url)),
  `${version}-${mode}`,
);
const db = await createDatabase("app", { databaseDir: dir });

// Names that older releases spell differently.
const works = (query) =>
  db.execute(query).then(
    () => true,
    () => false,
  );
const range = (await works("RETURN range(0, 1) AS v")) ? "range" : "list.range";
const point = await works(
  "RETURN point.distance(point({x: 1, y: 1}), point({x: 1, y: 2})) AS v",
);
const vector = (values) => ({
  kind: "vector",
  dimension: 3,
  coordinateType: "FLOAT32",
  values,
});

for (const statement of [
  "CREATE CONSTRAINT doc_key FOR (d:Doc) REQUIRE d.key IS UNIQUE",
  "CREATE RANGE INDEX doc_rank FOR (d:Doc) ON (d.rank)",
  "CREATE TEXT INDEX doc_title FOR (d:Doc) ON (d.title)",
  "CREATE POINT INDEX doc_place FOR (d:Doc) ON (d.place)",
  "CREATE FULLTEXT INDEX doc_words FOR (d:Doc) ON EACH [d.title, d.body]",
  "CREATE VECTOR INDEX doc_flat FOR (d:Doc) ON (d.flat) OPTIONS {indexConfig: " +
    "{`vector.dimensions`: 3, `vector.similarity_function`: 'euclidean'}}",
  "CREATE VECTOR INDEX doc_emb FOR (d:Doc) ON (d.emb) OPTIONS {indexConfig: " +
    "{`vector.dimensions`: 3, `vector.similarity_function`: 'euclidean', `vector.indexProvider`: 'hnsw'}}",
  "CREATE RANGE INDEX link_weight FOR ()-[l:LINK]-() ON (l.weight)",
]) {
  await db.execute(statement);
}

async function add(from, to) {
  for (let i = from; i < to; i++) {
    const params = {
      i,
      key: `doc:${i}`,
      title: `Title ${i}`,
      body: `common word${i % 10}`,
      v: vector([i, 1, 2]),
    };
    await db.execute(
      "CREATE (:Doc {key: $key, rank: $i, title: $title, body: $body, half: $i * 0.5, " +
        "tags: ['a', $body], even: $i % 2 = 0, flat: $v, emb: $v})",
      params,
    );
    if (point) {
      await db.execute(
        "MATCH (d:Doc {key: $key}) SET d.place = point({x: $i, y: 1}), d.day = date('2024-01-05')",
        params,
      );
    }
  }
  await db.execute(
    `UNWIND ${range}(${from}, ${to - 2}) AS i MATCH (a:Doc {rank: i}), (b:Doc {rank: i + 1}) ` +
      "CREATE (a)-[:LINK {weight: i}]->(b)",
  );
}

await add(0, 60);
await db.sync();
if (mode === "killed") {
  await add(100, 110);
  await db.execute("MATCH (d:Doc {key: 'doc:3'}) DETACH DELETE d");
  await db.execute(
    "MATCH (d:Doc {key: 'doc:5'}) SET d.rank = 500, d.title = 'Moved', d.body = 'moved'",
  );
  // Past the interval at which the log is synced.
  await new Promise((resolve) => setTimeout(resolve, 1500));
  process.kill(process.pid, "SIGKILL");
}
await db.dispose();
