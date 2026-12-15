/// <reference types="node" />
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { listenThenStart } from './listen-then-start.ts';

test('the service starts only once the listener is in place, so its first event is heard', async () => {
  const order: string[] = [];
  let finishListening = (_unlisten: () => void) => {};
  const listening = new Promise<() => void>((resolve) => { finishListening = resolve; });

  const result = listenThenStart(
    () => { order.push('listen'); return listening; },
    async () => { order.push('start'); },
    () => false,
  );
  await Promise.resolve();
  assert.deepEqual(order, ['listen']);

  const unlisten = () => {};
  finishListening(unlisten);
  assert.equal(await result, unlisten);
  assert.deepEqual(order, ['listen', 'start']);
});

test('a listener that registers after cancellation is removed and the service is not started', async () => {
  let removed = 0;
  let started = 0;
  const result = await listenThenStart(
    async () => () => { removed++; },
    async () => { started++; },
    () => true,
  );
  assert.deepEqual([result, removed, started], [null, 1, 0]);
});

test('a listener is removed when cancellation arrives while the service is starting', async () => {
  let removed = 0;
  let cancelled = false;
  const result = await listenThenStart(
    async () => () => { removed++; },
    async () => { cancelled = true; },
    () => cancelled,
  );
  assert.deepEqual([result, removed], [null, 1]);
});

test('a listener is removed when the service fails to start', async () => {
  let removed = 0;
  await assert.rejects(
    listenThenStart(
      async () => () => { removed++; },
      async () => { throw new Error('no service'); },
      () => false,
    ),
    /no service/,
  );
  assert.equal(removed, 1);
});
