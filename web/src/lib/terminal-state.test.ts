import assert from 'node:assert/strict';
import { test } from 'node:test';
import { CLOSE, idle, next, view, type Event, type Phase } from './terminal-state.ts';

const vm = { name: 'web', state: 'running' };
const connecting: Phase = { at: 'connecting', starting: false };
const starting: Phase = { at: 'connecting', starting: true };
const connected: Phase = { at: 'connected' };
const closed: Phase = { at: 'closed', why: 'Session ended.', next: 'reconnect' };

const run = (from: Phase, ...events: Event[]) => events.reduce(next, from);

test('a running VM connects by itself, a stopped one waits for a click', () => {
	assert.deepEqual(run(idle, { type: 'vm', running: true }), connecting);
	assert.deepEqual(run(idle, { type: 'vm', running: false }), idle);
	assert.deepEqual(run(idle, { type: 'connect', running: false }), starting);
});

test('hearing again that the VM runs never disturbs a session', () => {
	for (const phase of [connecting, starting, connected, closed]) {
		assert.equal(next(phase, { type: 'vm', running: true }), phase);
	}
});

test('a connection that starts the VM survives a stale "stopped"', () => {
	assert.equal(next(starting, { type: 'vm', running: false }), starting);
});

test('a VM that stops returns an open or ended terminal to idle', () => {
	assert.equal(next(connected, { type: 'vm', running: false }), idle);
	assert.equal(next(closed, { type: 'vm', running: false }), idle);
});

test('an ended session waits for a click', () => {
	const ended = run(connecting, { type: 'open' }, { type: 'close', code: CLOSE.normal, reason: 'exit 0' });
	assert.deepEqual(ended, { at: 'closed', why: 'Session ended (exit 0).', next: 'reconnect' });
	assert.equal(next(ended, { type: 'open' }), ended);
	assert.deepEqual(next(ended, { type: 'connect', running: true }), connecting);
});

test('a refusal because the VM is off offers to start it', () => {
	const refused = next(connecting, { type: 'close', code: CLOSE.notRunning, reason: '' });
	assert.equal(view(refused, vm).button, 'start');
	// The poll may still say it runs. The click must start it all the same.
	assert.deepEqual(next(refused, { type: 'connect', running: true }), starting);
});

test('late events do not revive an idle terminal', () => {
	assert.equal(next(idle, { type: 'open' }), idle);
	assert.equal(next(idle, { type: 'close', code: CLOSE.abnormal, reason: '' }), idle);
	assert.equal(next(idle, { type: 'load-failed', message: 'x' }), idle);
});

test('every phase has a badge, and only a settled one has a button', () => {
	assert.deepEqual(view(idle, { name: 'web', state: 'stopped' }), {
		badge: 'Disconnected',
		note: 'web is stopped.',
		button: 'start'
	});
	assert.deepEqual(view(starting, vm), { badge: 'Connecting', note: 'Starting web…', button: null });
	assert.deepEqual(view(connected, vm), { badge: 'Connected', note: '', button: null });
	assert.equal(view(closed, vm).button, 'reconnect');
});
