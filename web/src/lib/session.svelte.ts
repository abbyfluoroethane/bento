// What every page needs: who is signed in and the VMs they can see. The
// sidebar and the home page read the same list, polled every 10 s.

import { untrack } from 'svelte';
import { api, message, type Instance, type Usage, type Whoami } from './api.js';
import { Latest } from './latest.js';
import { every } from './poll.svelte.js';

const POLL_MS = 10_000;

/** Whether two API answers say the same thing. */
export const same = (a: unknown, b: unknown) => JSON.stringify(a) === JSON.stringify(b);

class Session {
	me = $state.raw<Whoami | null>(null);
	instances = $state.raw<Instance[]>([]);
	usage = $state.raw<Usage | null>(null);
	/** Why the last load failed, or null. */
	error = $state<string | null>(null);
	/** True once the first list arrived. */
	loaded = $state(false);
	/** When the list last arrived, so relative times move on between changes. */
	polledAt = $state(Date.now());
	owned = $derived(this.instances.filter((row) => !row.shared_with_me));
	shared = $derived(this.instances.filter((row) => row.shared_with_me));

	/** Loads of `me` and `usage`, and separately of the list: a change to a
	 *  row outdates only the list a poll in flight will bring. */
	#loads = new Latest();
	#lists = new Latest();

	async refresh() {
		const current = this.#loads.begin();
		const listCurrent = this.#lists.begin();
		try {
			// Who is signed in does not change while the page lives: ask until answered.
			const [me, list] = await Promise.all([
				this.me ?? api.whoami(current.signal),
				api.instances(listCurrent.signal)
			]);
			if (!current()) return;
			this.me = me;
			// An unchanged answer keeps the same objects, so nothing re-renders.
			if (!same(list.usage, this.usage)) this.usage = list.usage;
			if (listCurrent() && !same(list.instances, this.instances)) this.instances = list.instances;
			this.polledAt = Date.now();
			this.error = null;
		} catch (error) {
			if (!current()) return;
			this.error = message(error);
		}
		this.loaded = true;
	}

	/** Starts polling and returns the function that stops it. */
	start() {
		// `refresh` reads `me`, which must not restart the caller's effect.
		untrack(() => void this.refresh());
		return every(POLL_MS, () => void this.refresh());
	}

	/** Puts a row the user just changed into the list. A poll sent before the
	 *  change must not bring the old row back. */
	changed(instance: Instance) {
		this.#lists.supersede();
		this.put(instance);
	}

	/** Puts a polled row into the list. */
	put(instance: Instance) {
		const old = this.instances.find((row) => row.uuid === instance.uuid);
		if (old && same(old, instance)) return;
		const rest = this.instances.filter((row) => row.uuid !== instance.uuid);
		this.instances = [...rest, instance].sort((a, b) => a.name.localeCompare(b.name));
	}

	drop(uuid: string) {
		this.#lists.supersede();
		this.instances = this.instances.filter((row) => row.uuid !== uuid);
	}

	/** The `ssh` target for a VM: the VM name is the SSH user. */
	ssh(name: string) {
		return `ssh ${name}@${this.me?.base_domain ?? location.hostname}`;
	}

	/** The published URL of a VM. */
	url(name: string) {
		return `https://${name}.${this.me?.instance_domain ?? location.hostname}`;
	}
}

export const session = new Session();
