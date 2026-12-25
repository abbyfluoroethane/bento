import assert from 'node:assert/strict';
import { test } from 'node:test';
import { powerNote, type PowerFacts } from './power-note.ts';

const settled: PowerFacts = { state: 'running', desired_state: 'running', hardware: 'current' };

test('a VM that is as asked needs no note', () => {
	assert.equal(powerNote(settled), null);
	assert.equal(powerNote({ ...settled, state: 'stopped', desired_state: 'stopped' }), null);
});

test('a resized VM asks for a restart only while it runs', () => {
	const resized: PowerFacts = { ...settled, hardware: 'restart-pending' };
	assert.equal(powerNote(resized)?.action, 'restart');
	assert.equal(powerNote({ ...resized, state: 'stopped', desired_state: 'stopped' }), null);
});

test('a VM that went off by itself offers a start, one on its way does not', () => {
	assert.equal(powerNote({ ...settled, state: 'stopped' })?.action, 'start');
	assert.equal(powerNote({ ...settled, state: 'starting' }), null);
	assert.equal(powerNote({ ...settled, state: 'provisioning' }), null);
});

test('a stop in progress is not mistaken for anything', () => {
	assert.equal(powerNote({ ...settled, desired_state: 'stopped' }), null);
});
