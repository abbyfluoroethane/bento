import assert from 'node:assert/strict';
import { test } from 'node:test';
import { Latest } from './latest.ts';

test('only the newest load is current, whatever order they answer in', () => {
	const loads = new Latest();
	const old = loads.begin();
	const newer = loads.begin();
	assert.equal(newer(), true);
	assert.equal(old(), false);
});

test('a change makes the loads sent before it stale', () => {
	const loads = new Latest();
	const poll = loads.begin();
	loads.supersede();
	assert.equal(poll(), false);
	assert.equal(loads.begin()(), true);
});
