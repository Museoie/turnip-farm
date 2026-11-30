/**
 * Compares the transcripts two conformance runs left behind: every request a
 * test made and every upstream call the server made, Bun against Rust. The
 * test code is the same for both, so the exchanges line up one to one, and a
 * difference here is a difference between the servers even where no test
 * asserted on it.
 *
 *   bun conformance/compare.ts            # every file both targets ran
 *   bun conformance/compare.ts login      # only files whose name contains "login"
 *
 * Values that legitimately differ between two runs are masked first: ids the
 * server generates, timestamps, tokens, ports. Arrays of objects are compared
 * without regard to order, since rows keyed by random ids sort differently on
 * each run; tests assert order where it matters.
 */
import fs from "node:fs";
import path from "node:path";
import { TRANSCRIPT_DIR } from "./harness/config";
import type { HttpRecord, TranscriptRecord, UpstreamRecord } from "./harness/transcript";

const NOW = Date.now();
const DAY = 86_400_000;

const maskString = (text: string): string =>
  text
    .replace(/[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/gi, "<uuid>")
    .replace(/\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z/g, "<timestamp>")

    .replace(/[A-Za-z0-9_-]{20,}\.[A-Za-z0-9_-]{20,}\.[A-Za-z0-9_-]{20,}/g, "<jwt>")
    // Presigned URLs embed Amz dates without dashes (X-Amz-Date=20261127T123456Z
    // and the credential scope 20261127/auto/s3/aws4_request); the ISO
    // timestamp mask above would not catch them, so every run would diff.
    .replace(/\d{8}T\d{6}Z/g, "<amz-date>")
    .replace(/\d{8}(?=\/auto\/s3\/)/g, "<amz-date>")
    .replace(/[A-Za-z0-9_-]{40,}/g, "<token>")
    .replace(/(127\.0\.0\.1|localhost)(:|%3A)\d{2,5}/gi, "$1$2<port>")
    // The Apple authorization code's hex is sha256(randomSub)[0:8] and the
    // refresh token embeds the random sub itself
    // (`apple-refresh-001234.<32hex>.<4hex>-<seq>`); the test generates a
    // fresh sub per run, so both legitimately differ. Mask them narrowly,
    // keeping the deterministic `code-<seq>-` prefix and the sub's
    // `001234.` prefix and sequence number.
    .replace(/(code-\d+-)[0-9a-f]{8}/g, "$1<code-hex>")
    .replace(/(001234\.)[0-9a-f]{32}(\.)[0-9a-f]{4}/g, "$1<sub>$2<sub>")
    .replace(/\b\d{13}\b/g, (digits) => (Math.abs(Number(digits) - NOW) < 3 * DAY ? "<epoch-ms>" : digits))
    .replace(/\b1\d{9}\b/g, (digits) => `<epoch-s:day ${Math.round(Number(digits) / 86_400)}>`);

const canonical = (value: unknown): unknown => {
  if (typeof value === "string") return maskString(value);
  if (typeof value === "number") return Math.abs(value - NOW) < 3 * DAY ? "<epoch-ms>" : value;
  if (Array.isArray(value)) {
    const items = value.map(canonical);
    const allObjects = items.length > 1 && items.every((item) => typeof item === "object" && item !== null);
    return allObjects ? [...items].sort((a, b) => (JSON.stringify(a) < JSON.stringify(b) ? -1 : 1)) : items;
  }
  if (typeof value === "object" && value !== null) {
    const sorted: Record<string, unknown> = {};
    for (const key of Object.keys(value).sort()) sorted[maskString(key)] = canonical((value as Record<string, unknown>)[key]);
    return sorted;
  }
  return value;
};

const differences = (left: unknown, right: unknown, at: string, out: string[]): void => {
  if (out.length >= 12) return;
  if (JSON.stringify(left) === JSON.stringify(right)) return;
  const bothObjects =
    typeof left === "object" && left !== null && typeof right === "object" && right !== null &&
    Array.isArray(left) === Array.isArray(right);
  if (!bothObjects) {
    const show = (value: unknown) => {
      const text = value === undefined ? "(absent)" : JSON.stringify(value);
      return text.length > 300 ? `${text.slice(0, 300)}…` : text;
    };
    out.push(`    ${at || "(whole value)"}\n      bun:  ${show(left)}\n      rust: ${show(right)}`);
    return;
  }
  const keys = new Set([...Object.keys(left as object), ...Object.keys(right as object)]);
  for (const key of keys) {
    differences(
      (left as Record<string, unknown>)[key],
      (right as Record<string, unknown>)[key],
      Array.isArray(left) ? `${at}[${key}]` : at ? `${at}.${key}` : key,
      out,
    );
  }
};

/**
 * Pairs two sequences by their longest common subsequence, so a request one
 * server never got (a test that stopped early on it) shows as missing instead
 * of shifting every pairing after it.
 */
const align = (left: string[], right: string[]): { bun?: number; rust?: number }[] => {
  const lcs: number[][] = Array.from({ length: left.length + 1 }, () => new Array(right.length + 1).fill(0));
  for (let i = left.length - 1; i >= 0; i--) {
    for (let j = right.length - 1; j >= 0; j--) {
      lcs[i][j] = left[i] === right[j] ? lcs[i + 1][j + 1] + 1 : Math.max(lcs[i + 1][j], lcs[i][j + 1]);
    }
  }
  const steps: { bun?: number; rust?: number }[] = [];
  let [i, j] = [0, 0];
  while (i < left.length || j < right.length) {
    if (i < left.length && j < right.length && left[i] === right[j]) steps.push({ bun: i++, rust: j++ });
    else if (j < right.length && (i === left.length || lcs[i][j + 1] >= lcs[i + 1][j])) steps.push({ rust: j++ });
    else steps.push({ bun: i++ });
  }
  return steps;
};

const read = (target: string, file: string): TranscriptRecord[] =>
  JSON.parse(fs.readFileSync(path.join(TRANSCRIPT_DIR, target, file), "utf8"));

const httpOf = (records: TranscriptRecord[]): HttpRecord[] =>
  records.filter((r): r is HttpRecord => r.kind === "http").sort((a, b) => a.seq - b.seq);

/** Upstream calls grouped by started server and host, each group in arrival order. */
const upstreamOf = (records: TranscriptRecord[]): Map<string, UpstreamRecord[]> => {
  const groups = new Map<string, UpstreamRecord[]>();
  for (const record of records) {
    if (record.kind !== "upstream") continue;
    const key = `server ${record.stack} → ${record.host}`;
    groups.set(key, [...(groups.get(key) ?? []), record]);
  }
  return groups;
};

/**
 * The ingest poller's empty LIST: `GET /<bucket>?list-type=2&…&prefix=staging%2F`,
 * the background check for staged blobs. The poller ticks every 100 ms, so
 * how many of these a run makes depends on wall-clock time — the Rust run
 * takes longer, so it ticks more — not on any server difference. The work a
 * LIST triggers (GET staging, PUT poses, DELETE staging) is still compared,
 * so a broken poller is still caught: no work calls, or a LIST whose query
 * differs from this exact one (not filtered) that the other side lacks.
 */
const isPollerList = (r: UpstreamRecord): boolean =>
  r.method === "GET" && r.path === "/turnip-conformance" && r.search === "list-type=2&max-keys=1000&prefix=staging%2F";

export const compareTranscripts = (filter: string[] = []): { compared: number; problems: string[] } => {
  const list = (target: string) => {
    try {
      return fs.readdirSync(path.join(TRANSCRIPT_DIR, target)).filter((f) => f.endsWith(".json"));
    } catch {
      return [];
    }
  };
  const bunFiles = list("bun");
  const rustFiles = new Set(list("rust"));
  const problems: string[] = [];
  let compared = 0;

  for (const file of bunFiles.sort()) {
    if (filter.length > 0 && !filter.some((f) => file.includes(f))) continue;
    if (!rustFiles.has(file)) continue;
    compared++;
    const name = file.replace(/\.json$/, "").replace(/__/g, "/");
    const [bun, rust] = [read("bun", file), read("rust", file)];

    const [bunHttp, rustHttp] = [httpOf(bun), httpOf(rust)];
    const signature = (r: HttpRecord) => `${r.stack} ${r.method} ${maskString(r.path)}`;
    for (const step of align(bunHttp.map(signature), rustHttp.map(signature))) {
      if (step.bun === undefined) {
        const r = rustHttp[step.rust!];
        problems.push(`${name}: only rust answered request #${r.seq} ${r.method} ${maskString(r.path)}`);
        continue;
      }
      if (step.rust === undefined) {
        const r = bunHttp[step.bun];
        problems.push(`${name}: only bun answered request #${r.seq} ${r.method} ${maskString(r.path)}`);
        continue;
      }
      const [a, b] = [bunHttp[step.bun], rustHttp[step.rust]];
      const pick = (r: HttpRecord) => canonical({ status: r.status, headers: r.headers, body: r.body });
      const out: string[] = [];
      differences(pick(a), pick(b), "", out);
      if (out.length > 0) problems.push(`${name}: request #${a.seq} ${a.method} ${maskString(a.path)}\n${out.join("\n")}`);
    }

    const [bunUp, rustUp] = [upstreamOf(bun), upstreamOf(rust)];
    for (const key of new Set([...bunUp.keys(), ...rustUp.keys()])) {
      const pick = (records: UpstreamRecord[] | undefined) => {
        // The poller's empty LISTs are timing-dependent background noise
        // (see isPollerList): exclude them, compare the work they trigger.
        const listed = (records ?? []).filter((r) => !isPollerList(r));
        // Collapse a consecutive duplicate GET of the same staged blob.
        // The poller re-attempts a staged blob that failed ingest on every
        // tick until the test deletes it, so how many times it GETs a
        // poisoned blob depends on wall-clock time (one more tick on the
        // slower run = one more GET), not on a server difference. The first
        // GET proves the poller attempted the blob. It also absorbs Bun's
        // double read of a staged blob (canonicalize for the digest, then
        // again for the PUT body) where the Rust worker reads it once — the
        // two GETs are consecutive, so the collapse folds them into one.
        // A re-ingest's second GET is NOT collapsed: the first ingest's PUT
        // + DELETE sit between the two GETs, so they are not consecutive.
        const list: UpstreamRecord[] = [];
        for (const r of listed) {
          const prev = list[list.length - 1];
          if (
            prev && r.method === "GET" && prev.method === "GET" && r.path === prev.path &&
            r.path.startsWith("/turnip-conformance/staging/")
          ) continue;
          list.push(r);
        }
        const calls = list.map((r) => JSON.stringify(canonical({ call: `${r.method} ${r.path}`, search: r.search, body: r.body })));
        // The calls of one `unordered` window arrive in no fixed order: compare them sorted.
        for (let start = 0; start < list.length; ) {
          let end = start + 1;
          const window = list[start].unordered;
          if (window !== undefined) while (end < list.length && list[end].unordered === window) end++;
          if (end - start > 1) calls.splice(start, end - start, ...calls.slice(start, end).sort());
          start = end;
        }
        return calls;
      };
      const [a, b] = [pick(bunUp.get(key)), pick(rustUp.get(key))];
      if (a.length !== b.length) problems.push(`${name}: ${key}: bun made ${a.length} calls, rust ${b.length}`);
      for (let i = 0; i < Math.min(a.length, b.length); i++) {
        if (a[i] === b[i]) continue;
        const out: string[] = [];
        differences(JSON.parse(a[i]), JSON.parse(b[i]), "", out);
        problems.push(`${name}: ${key}: call #${i + 1}\n${out.join("\n")}`);
      }
    }
  }
  return { compared, problems };
};

if (import.meta.main) {
  const { compared, problems } = compareTranscripts(process.argv.slice(2));
  if (compared === 0) {
    console.error("No transcripts to compare: run the suite against both targets first.");
    process.exit(2);
  }
  if (problems.length > 0) {
    console.error(`The servers answered differently in ${problems.length} place(s):\n`);
    for (const problem of problems) console.error(`  ${problem}\n`);
    process.exit(1);
  }
  console.log(`Bun and Rust transcripts match across ${compared} test file(s).`);
}
