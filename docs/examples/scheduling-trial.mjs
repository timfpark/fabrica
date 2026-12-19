// Offline arithmetic for the verified inputs described in ../scheduling-trial.md.
import assert from "node:assert/strict";

const period = 14 * 86400000;

export function measure(repo, date, events, merges, credits) {
  const start = Date.parse(`${date}T00:00:00Z`);
  assert(Number.isFinite(start), "expected a UTC start date");
  const inside = time => start <= time && time < start + period;
  const claims = new Map();
  for (const e of events) {
    if (e.repo !== repo || (e.workflow ?? "feature_delivery") !== "feature_delivery" ||
        e.event !== "work.claimed" || e.tier !== 3 || e.target_type !== "issue") continue;
    assert(e.event_id && Number.isSafeInteger(e.target_number) && Number.isFinite(Date.parse(e.ts)));
    if (claims.has(e.event_id)) assert.deepEqual(e, claims.get(e.event_id));
    claims.set(e.event_id, e);
  }

  const first = new Map();
  for (const e of claims.values()) {
    const time = Date.parse(e.ts);
    const previous = first.get(e.target_number);
    if (!previous || time < previous.time) first.set(e.target_number, { time, ambiguous: false });
    else if (time === previous.time) previous.ambiguous = true;
  }
  const waits = [];
  const policies = { off: 0, prefer: 0, unknown: 0 };
  let yes = 0, no = 0, unknown = 0;
  for (const e of claims.values()) {
    const time = Date.parse(e.ts);
    if (!inside(time)) continue;
    if (e.conflict_policy === "off" || e.conflict_policy === "prefer") policies[e.conflict_policy]++;
    else policies.unknown++;
    if (e.reordered === true) yes++;
    else if (e.reordered === false) no++;
    else unknown++;
    const earliest = first.get(e.target_number);
    if (earliest.ambiguous || earliest.time !== time) continue;
    const ms = e.queue_wait_ms;
    if (e.triaged_at && Number.isSafeInteger(ms) && ms >= 0 &&
        time - Date.parse(e.triaged_at) === ms) waits.push(ms);
  }
  waits.sort((a, b) => a - b);
  const p95 = waits[Math.ceil(0.95 * waits.length) - 1] ?? null;
  const total = yes + no + unknown;
  const initial = [...first.values()].filter(e => inside(e.time)).length;
  const prs = new Map();
  for (const m of merges) {
    if (m.repo !== repo) continue;
    const time = Date.parse(m.merged_at);
    assert(Number.isSafeInteger(m.number) && m.number > 0 && Number.isFinite(time));
    if (prs.has(m.number)) assert.equal(time, prs.get(m.number), "conflicting merge times");
    prs.set(m.number, time);
  }
  const count = [...prs.values()].filter(inside).length;
  return {
    policies, yes, no, unknown, total,
    shareBounds: total ? [yes / total, (yes + unknown) / total] : null,
    initial, measured: waits.length, p95, roundedSeconds: p95 > 0 ? Math.ceil(p95 / 1000) : null,
    merges: count, perDay: count / 14,
    creditsPerMerge: count && Number.isFinite(credits) && credits >= 0 ? credits / count : null,
  };
}

if (import.meta.main) {
  const repo = "example/demo", date = "2027-01-01";
  const at = ms => new Date(Date.parse(date) + ms).toISOString();
  const claim = (id, issue, ms, reordered) => ({
    repo, event_id: id, event: "work.claimed", tier: 3, target_type: "issue", target_number: issue,
    ts: at(ms), triaged_at: at(0), queue_wait_ms: ms, conflict_policy: "prefer", reordered,
  });
  const one = claim("a", 1, 60001, true);
  const fallback = { ...claim("b", 2, 5000, false), triaged_at: null, issue_created_at: at(0) };
  const reclaim = claim("c", 2, 90000, false);
  const events = [
    one, one, reclaim, fallback, claim("d", 3, 120000), claim("e", 3, -1), claim("f", 4, period),
    { ...one, event_id: "g", tier: 1 }, { ...one, event_id: "h", event: "work.claim_lost" },
  ];
  const pr = (number, ms) => ({ repo, number, merged_at: at(ms) });
  const merges = [pr(7, 0), pr(7, 0), pr(8, period - 1), pr(9, period),
                  { ...pr(10, 0), repo: "example/other" }];
  const result = measure(repo, date, events, merges, 30);
  assert.deepEqual(result, {
    policies: { off: 0, prefer: 4, unknown: 0 }, yes: 1, no: 2, unknown: 1, total: 4,
    shareBounds: [0.25, 0.5], initial: 2, measured: 1, p95: 60001, roundedSeconds: 61,
    merges: 2, perDay: 2 / 14, creditsPerMerge: 15,
  });
  const missing = measure(repo, date, [fallback, reclaim], merges, null);
  assert.equal(missing.p95, null);
  assert.equal(missing.creditsPerMerge, null);
  const tied = measure(repo, date, [one, { ...one, event_id: "tie" }], [], 0);
  assert.equal(tied.measured, 0);
  assert.equal(tied.creditsPerMerge, null);
  const baseline = Array.from({ length: 20 }, (_, i) => ({
    ...claim(String(i), i + 1, (i + 1) * 1000, false), conflict_policy: "off",
  }));
  assert.equal(measure(repo, date, baseline, [], 0).p95, 19000);
  console.log(result);
}
