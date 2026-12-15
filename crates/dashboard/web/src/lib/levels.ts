// The three share levels as the dashboard names them (SPEC 13.6). Each one
// includes the ones before it.

import type { Access } from './api.js';

export const levels: { value: Access; label: string; grants: string }[] = [
	{ value: 'visit', label: 'Can visit', grants: 'Website only' },
	{ value: 'connect', label: 'Can connect', grants: 'Website, SSH, and terminal' },
	{ value: 'manage', label: 'Can manage', grants: 'Everything except deleting and sharing' }
];

export function levelLabel(level: Access): string {
	return levels.find((l) => l.value === level)?.label ?? level;
}

/** "can visit", "can connect to", "can manage": for a sentence about a VM. */
export function levelPhrase(level: Access): string {
	return { visit: 'can visit', connect: 'can connect to', manage: 'can manage' }[level];
}
