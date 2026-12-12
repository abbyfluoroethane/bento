// The VM a /vm/{uuid} page shows, shared by its tabs. The state is polled
// every 10 s like the list (SPEC 17.4).

import { getContext, setContext } from 'svelte';
import { api, ApiError, message, type Instance } from './api.js';
import { session } from './session.svelte.js';

const KEY = Symbol('vm');

export class VmPage {
	vm = $state<Instance | null>(null);
	error = $state<string | null>(null);
	missing = $state(false);

	constructor(readonly uuid: string) {}

	get owner() {
		return this.vm !== null && !this.vm.shared_with_me;
	}

	async refresh() {
		try {
			this.vm = await api.instance(this.uuid);
			session.put(this.vm);
			this.error = null;
		} catch (error) {
			// A stranger gets the same 404 as an unknown UUID (SPEC 17.6).
			if (error instanceof ApiError && error.status === 404) this.missing = true;
			else this.error = message(error);
		}
	}

	/** Takes a row the API returned after a change. */
	set(vm: Instance) {
		this.vm = vm;
		session.put(vm);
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
