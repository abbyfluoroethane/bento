// Loads a value now and again on an interval while the page is visible.
// The charts poll at the sampler's pace (SPEC 17.7).

import { message } from './api.js';

export class Poll<T> {
	value = $state<T | null>(null);
	error = $state<string | null>(null);
	loading = $state(true);

	constructor(
		private load: () => Promise<T>,
		private everyMs = 30_000
	) {}

	async refresh() {
		try {
			this.value = await this.load();
			this.error = null;
		} catch (error) {
			this.error = message(error);
		} finally {
			this.loading = false;
		}
	}

	/** For `$effect`: starts polling and returns the stop function. */
	start = () => {
		void this.refresh();
		const timer = setInterval(() => {
			if (document.visibilityState === 'visible') void this.refresh();
		}, this.everyMs);
		return () => clearInterval(timer);
	};
}
