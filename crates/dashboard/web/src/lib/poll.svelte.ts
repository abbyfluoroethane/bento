// Loads a value now and again on an interval while the page is visible.
// The charts poll at the sampler's pace (SPEC 17.7).

import { message } from './api.js';
import { Latest } from './latest.js';

export class Poll<T> {
	value = $state<T | null>(null);
	error = $state<string | null>(null);
	loading = $state(true);

	#loads = new Latest();

	constructor(
		private load: () => Promise<T>,
		private everyMs = 30_000
	) {}

	async refresh() {
		const current = this.#loads.begin();
		try {
			const value = await this.load();
			if (!current()) return;
			this.value = value;
			this.error = null;
		} catch (error) {
			if (!current()) return;
			this.error = message(error);
		}
		this.loading = false;
	}

	/** For `$effect`: starts polling and returns the stop function. State that
	 *  `load` reads before its first await restarts the effect, so a page that
	 *  changes a parameter needs no second effect to reload. */
	start = () => {
		void this.refresh();
		const timer = setInterval(() => {
			if (document.visibilityState === 'visible') void this.refresh();
		}, this.everyMs);
		return () => clearInterval(timer);
	};
}
