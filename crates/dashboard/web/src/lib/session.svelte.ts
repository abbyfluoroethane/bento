// What every page needs: who is signed in and the VMs they can see. The
// sidebar and the home page read the same list, polled every 10 s
// (SPEC 17.4).

import { api, message, type Instance, type Usage, type Whoami } from './api.js';
import { Latest } from './latest.js';

const POLL_MS = 10_000;

class Session {
	me = $state<Whoami | null>(null);
	instances = $state<Instance[]>([]);
	usage = $state<Usage | null>(null);
	/** Why the last load failed, or null. */
	error = $state<string | null>(null);
	/** True once the first list arrived. */
	loaded = $state(false);

	/** Loads of `me` and `usage`, and separately of the list: a change to a
	 *  row outdates only the list a poll in flight will bring. */
	#loads = new Latest();
	#lists = new Latest();
	#timer: ReturnType<typeof setInterval> | null = null;

	async refresh() {
		const current = this.#loads.begin();
		const listCurrent = this.#lists.begin();
		try {
			const [me, list] = await Promise.all([api.whoami(), api.instances()]);
			if (!current()) return;
			this.me = me;
			this.usage = list.usage;
			if (listCurrent()) this.instances = list.instances;
			this.error = null;
		} catch (error) {
			if (!current()) return;
			this.error = message(error);
		}
		this.loaded = true;
	}

	/** Starts polling and returns the function that stops it. */
	start() {
		void this.refresh();
		this.#timer ??= setInterval(() => {
			if (document.visibilityState === 'visible') void this.refresh();
		}, POLL_MS);
		return () => {
			if (this.#timer) clearInterval(this.#timer);
			this.#timer = null;
		};
	}

	/** Puts a row the user just changed into the list. A poll sent before the
	 *  change must not bring the old row back. */
	changed(instance: Instance) {
		this.#lists.supersede();
		this.put(instance);
	}

	/** Puts a polled row into the list. */
	put(instance: Instance) {
		const rest = this.instances.filter((row) => row.uuid !== instance.uuid);
		this.instances = [...rest, instance].sort((a, b) => a.name.localeCompare(b.name));
	}

	drop(uuid: string) {
		this.#lists.supersede();
		this.instances = this.instances.filter((row) => row.uuid !== uuid);
	}

	get owned() {
		return this.instances.filter((row) => !row.shared_with_me);
	}

	get shared() {
		return this.instances.filter((row) => row.shared_with_me);
	}

	/** The `ssh` target for a VM: the VM name is the SSH user (SPEC 12). */
	ssh(name: string) {
		return `ssh ${name}@${this.me?.base_domain ?? location.hostname}`;
	}

	/** The published URL of a VM (SPEC 10.1). */
	url(name: string) {
		return `https://${name}.${this.me?.instance_domain ?? location.hostname}`;
	}
}

export const session = new Session();
