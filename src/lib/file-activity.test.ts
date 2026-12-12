/// <reference types="node" />
import assert from 'node:assert/strict';
import { test } from 'node:test';
import {
  withFileChangeBacklog,
  withFileChanges,
  withUploadStatusBacklog,
  withUploadStatuses,
} from './file-activity.ts';

type Change = { path: string; event_type: string; timestamp: number };
type Statuses = ReturnType<typeof withUploadStatuses>;
type Status = Parameters<typeof withUploadStatuses>[1][number];

const change = (path: string, event_type = 'modified', timestamp = 0): Change => ({
  path,
  event_type,
  timestamp,
});
const paths = (changes: Change[]) => changes.map((c) => c.path);

// What the window did when every change was an event of its own.
function oneAtATime(shown: Change[], changes: Change[], limit: number): Change[] {
  for (const c of changes) {
    shown = [c, ...shown.filter((s) => s.path !== c.path)].slice(0, limit);
  }
  return shown;
}

function statusesOneAtATime(held: Statuses, statuses: Status[], limit: number) {
  for (const s of statuses) {
    held = new Map(held);
    held.delete(s.relative_path);
    held.set(s.relative_path, s.status);
    if (held.size > limit) held.delete(held.keys().next().value!);
  }
  return held;
}

// What the backend sends for these statuses when it gathers them: the latest
// per file, in the order they last changed, and no more than the limit.
function asSentGathered(statuses: Status[], limit: number): Status[] {
  const latest = new Map<string, Status>();
  for (const s of statuses) {
    latest.delete(s.relative_path);
    latest.set(s.relative_path, s);
  }
  return [...latest.values()].slice(-limit);
}

// A small repeatable random source, so a failure can be reproduced
function random(seed: number) {
  return () => {
    seed = (seed * 1664525 + 1013904223) >>> 0;
    return seed / 2 ** 32;
  };
}

test('the newest change is listed first', () => {
  const shown = withFileChanges([change('old')], [change('a'), change('b')]);
  assert.deepEqual(paths(shown), ['b', 'a', 'old']);
});

test('a file that changes again moves to the top and is listed once', () => {
  const shown = withFileChanges(
    [change('a', 'initial'), change('b', 'initial'), change('c', 'initial')],
    [change('c', 'modified'), change('a', 'deleted')]
  );
  assert.deepEqual(paths(shown), ['a', 'c', 'b']);
  assert.equal(shown[0].event_type, 'deleted');
  assert.equal(shown[1].event_type, 'modified');
});

test('a path twice in one event is listed once, as it was last', () => {
  const shown = withFileChanges(
    [],
    [change('a', 'created'), change('b'), change('a', 'deleted')]
  );
  assert.deepEqual(paths(shown), ['a', 'b']);
  assert.equal(shown[0].event_type, 'deleted');
});

test('the list keeps only the newest changes', () => {
  const shown = withFileChanges(
    [change('x'), change('y')],
    [change('a'), change('b'), change('c')],
    4
  );
  assert.deepEqual(paths(shown), ['c', 'b', 'a', 'x']);
  assert.deepEqual(
    paths(withFileChanges([change('x')], [change('a'), change('b'), change('c')], 2)),
    ['c', 'b']
  );
});

test('an event with no changes leaves the list as it is, so nothing redraws', () => {
  const shown = [change('a')];
  assert.equal(withFileChanges(shown, []), shown);
  const held = new Map([['a', 'queued' as const]]);
  assert.equal(withUploadStatuses(held, []), held);
  assert.equal(withFileChangeBacklog(shown, []), shown);
  assert.equal(withUploadStatusBacklog(held, []), held);
});

test('a row whose file did not change is the same object, so it is not redrawn', () => {
  const untouched = change('untouched');
  const shown = withFileChanges([untouched, change('a')], [change('a', 'deleted')]);
  assert.equal(shown[1], untouched);
});

test('the list is not changed in place', () => {
  const shown = [change('a')];
  const held = new Map([['a', 'queued' as const]]);
  withFileChanges(shown, [change('b')]);
  withUploadStatuses(held, [{ relative_path: 'b', status: 'queued' }]);
  assert.deepEqual(paths(shown), ['a']);
  assert.deepEqual([...held.keys()], ['a']);
});

test('gathered changes leave the same list as the same changes one at a time', () => {
  const next = random(42);
  for (let run = 0; run < 200; run++) {
    const limit = 1 + Math.floor(next() * 12);
    let gathered: Change[] = [];
    let single: Change[] = [];
    for (let event = 0; event < 8; event++) {
      const changes = Array.from({ length: Math.floor(next() * 30) }, (_, i) =>
        change(`f${Math.floor(next() * 20)}`, 'modified', run * 1000 + event * 100 + i)
      );
      gathered = withFileChanges(gathered, changes, limit);
      single = oneAtATime(single, changes, limit);
      assert.deepEqual(gathered, single, `run ${run}, event ${event}, limit ${limit}`);
    }
  }
});

test('a status replaces the one held for the same file', () => {
  const held = withUploadStatuses(new Map([['a', 'queued' as const]]), [
    { relative_path: 'a', status: 'uploading' },
    { relative_path: 'b', status: 'queued' },
    { relative_path: 'a', status: 'uploaded' },
  ]);
  assert.deepEqual([...held], [
    ['b', 'queued'],
    ['a', 'uploaded'],
  ]);
});

// The file held longest gets a status, then a new file arrives, then the
// first file's final status. Sent gathered that is two statuses, and the new
// file's must not push the first file out for good.
test('a file whose status changes around a new file keeps its final status at the limit', () => {
  const held: Statuses = new Map([
    ['a', 'queued'],
    ['b', 'queued'],
    ['c', 'queued'],
  ]);
  const statuses: Status[] = [
    { relative_path: 'a', status: 'uploading' },
    { relative_path: 'new', status: 'queued' },
    { relative_path: 'a', status: 'uploaded' },
  ];

  const gathered = withUploadStatuses(held, asSentGathered(statuses, 3), 3);

  assert.deepEqual([...gathered], [
    ['c', 'queued'],
    ['new', 'queued'],
    ['a', 'uploaded'],
  ]);
  assert.deepEqual([...gathered], [...statusesOneAtATime(held, statuses, 3)]);
});

test('the statuses held longest are dropped past the limit', () => {
  const held = withUploadStatuses(
    new Map([
      ['a', 'queued' as const],
      ['b', 'queued' as const],
    ]),
    [
      { relative_path: 'c', status: 'queued' },
      { relative_path: 'd', status: 'queued' },
    ],
    3
  );
  assert.deepEqual([...held.keys()], ['b', 'c', 'd']);
});

test('gathered statuses leave the same statuses as one at a time', () => {
  const next = random(7);
  const kinds: Status['status'][] = ['queued', 'uploading', 'uploaded', 'failed'];
  for (let run = 0; run < 200; run++) {
    const limit = 1 + Math.floor(next() * 12);
    let gathered: Statuses = new Map();
    let single: Statuses = new Map();
    for (let event = 0; event < 8; event++) {
      const statuses = Array.from({ length: Math.floor(next() * 30) }, () => ({
        relative_path: `f${Math.floor(next() * 20)}`,
        status: kinds[Math.floor(next() * kinds.length)],
      }));
      gathered = withUploadStatuses(gathered, asSentGathered(statuses, limit), limit);
      single = statusesOneAtATime(single, statuses, limit);
      assert.deepEqual([...gathered], [...single], `run ${run}, event ${event}`);
    }
  }
});

test('the backlog fills in what was missed, behind what arrived live', () => {
  const shown = withFileChangeBacklog(
    [change('live', 'modified')],
    [change('live', 'initial'), change('missed-2'), change('missed-1')]
  );
  assert.deepEqual(paths(shown), ['live', 'missed-2', 'missed-1']);
  assert.equal(shown[0].event_type, 'modified');
  assert.deepEqual(
    paths(withFileChangeBacklog([change('live')], [change('a'), change('b')], 2)),
    ['live', 'a']
  );
});

test('a live status wins over the backlog and the oldest backlog entries go first', () => {
  const held = withUploadStatusBacklog(
    new Map([['live', 'uploaded' as const]]),
    [
      { relative_path: 'old', status: 'queued' },
      { relative_path: 'live', status: 'queued' },
      { relative_path: 'new', status: 'queued' },
    ],
    2
  );
  // The live one is the newest of them, so it is last to be dropped
  assert.deepEqual([...held], [
    ['new', 'queued'],
    ['live', 'uploaded'],
  ]);
});

// The first scan of a 100,000-file folder: the window used to apply 100,000
// events, each rebuilding its 500-row list. It now applies about a dozen.
test('a large scan is far less work gathered than one change at a time', () => {
  const scan = Array.from({ length: 100_000 }, (_, i) =>
    change(`/watched/run-${Math.floor(i / 1000)}/reading-${i}.csv`, 'initial', i)
  );

  let started = performance.now();
  const single = oneAtATime([], scan, 500);
  const singleMs = performance.now() - started;

  started = performance.now();
  let gathered: Change[] = [];
  let events = 0;
  // As the backend sends them: the newest 500 of each tenth of the scan
  for (let at = 0; at < scan.length; at += 10_000) {
    gathered = withFileChanges(gathered, scan.slice(at, at + 10_000).slice(-500), 500);
    events++;
  }
  const gatheredMs = performance.now() - started;

  assert.deepEqual(gathered, single);
  console.log(
    `100,000 changes: ${scan.length} list updates in ${singleMs.toFixed(0)}ms one at a time, ` +
      `${events} in ${gatheredMs.toFixed(2)}ms gathered`
  );
  assert.ok(gatheredMs * 20 < singleMs, `${gatheredMs}ms gathered, ${singleMs}ms singly`);
});
