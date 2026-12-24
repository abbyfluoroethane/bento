// The VM a /vm/{uuid} page shows, shared by its tabs. The state is polled
// every 10 s like the list (SPEC 17.4).

import { getContext, setContext } from 'svelte';
import { api, ApiError, message, type Instance } from './api.js';
import { Latest } from './latest.js';
import { session } from './session.svelte.js';

const KEY = Symbol('vm');

export class VmPage {
	vm = $state<Instance | null>(null);
	error = $state<string | null>(null);
	missing = $state(false);

	#loads = new Latest();

	constructor(readonly uuid: string) {}

	get owner() {
		return this.vm?.access === 'owner';
	}

	/** May change the VM: the owner, or a share at the manage level
	 *  (SPEC 13.6). Delete and sharing stay with the owner. */
	get manage() {
		return this.vm?.access === 'owner' || this.vm?.access === 'manage';
	}

	async refresh() {
		const current = this.#loads.begin();
		try {
			const vm = await api.instance(this.uuid);
			if (!current()) return;
			this.vm = vm;
			session.put(vm);
			this.error = null;
		} catch (error) {
			if (!current()) return;
			// A stranger gets the same 404 as an unknown UUID (SPEC 17.6).
			if (error instanceof ApiError && error.status === 404) this.missing = true;
			else this.error = message(error);
		}
	}

	/** Takes a row the API returned after a change. */
	set(vm: Instance) {
		this.#loads.supersede();
		this.vm = vm;
		session.changed(vm);
	}

	start = () => {
		void this.refresh();
		const timer = setInterval(() => {
			if (document.visibilityState === 'visible') void this.refresh();
		}, 10_000);
		return () => clearInterval(timer);
	};
}

export function provideVm(page: VmPage) {
	setContext(KEY, page);
}

export function useVm(): VmPage {
	return getContext<VmPage>(KEY);
}
