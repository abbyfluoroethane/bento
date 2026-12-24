// Power actions and delete, with the toast each one shows. A page that
// changes a VM refreshes the shared list so the sidebar follows.

import { toast } from 'svelte-sonner';
import { goto } from '$app/navigation';
import { api, message, type Instance } from './api.js';
import { session } from './session.svelte.js';
import { confirm } from './confirm.svelte.js';

const verbs = {
	start: ['Starting', 'Started'],
	stop: ['Stopping', 'Stopped'],
	restart: ['Restarting', 'Restarted']
} as const;

const questions = {
	start: { action: 'Start', body: 'This VM will be started.' },
	stop: { action: 'Stop', body: 'This VM will be shut down. Any open sessions will be closed.' },
	restart: { action: 'Restart', body: 'This VM will be restarted. Any open sessions will be closed.' }
} as const;

/** Starts, stops, or restarts a VM, after the user confirms. */
export function power(vm: Instance, action: 'start' | 'stop' | 'restart') {
	const { action: label, body } = questions[action];
	confirm.ask({ title: `${label} ${vm.name}?`, body, action: label, run: () => runPower(vm, action) });
}

async function runPower(vm: Instance, action: 'start' | 'stop' | 'restart') {
	const [doing, done] = verbs[action];
	const id = toast.loading(`${doing} ${vm.name}…`);
	try {
		await api.action(vm.uuid, action);
		toast.success(`${done} ${vm.name}`, { id });
		void session.refresh();
	} catch (error) {
		toast.error(`Failed to ${action} ${vm.name}`, { id, description: message(error) });
	}
}

/** Deletes a VM. The dialog that asks first is the caller's (SPEC 17.4). */
export async function remove(vm: Instance) {
	try {
		await api.remove(vm.uuid);
		session.drop(vm.uuid);
		toast.success(`Deleted ${vm.name}`);
		await goto('/');
	} catch (error) {
		toast.error(`Failed to delete ${vm.name}`, { description: message(error) });
		throw error;
	}
}
