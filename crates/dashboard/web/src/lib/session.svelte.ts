// What every page needs: who is signed in and the VMs they can see. The
// sidebar and the home page read the same list, polled every 10 s
// (SPEC 17.4).

import { api, message, type Instance, type Usage, type Whoami } from './api.js';

const POLL_MS = 10_000;

class Session {
	me = $state<Whoami | null>(null);
	instances = $state<Instance[]>([]);
	usage = $state<Usage | null>(null);
	/** Why the last load failed, or null. */
	error = $state<string | null>(null);
	/** True once the first list arrived. */
	loaded = $state(false);

	#timer: ReturnType<typeof setInterval> | null = null;

	async refresh() {
		try {
			const [me, list] = await Promise.all([api.whoami(), api.instances()]);
			this.me = me;
			this.instances = list.instances;
			this.usage = list.usage;
			this.error = null;
		} catch (error) {
			this.error = message(error);
		} finally {
			this.loaded = true;
		}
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

	/** Puts a changed row into the list without waiting for the poll. */
	put(instance: Instance) {
		const rest = this.instances.filter((row) => row.uuid !== instance.uuid);
		this.instances = [...rest, instance].sort((a, b) => a.name.localeCompare(b.name));
	}

	drop(uuid: string) {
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
