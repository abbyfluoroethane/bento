// Loads a value now and again on an interval while the page is visible.
// The charts poll at the sampler's pace.

import { message } from './api.js';
import { Latest } from './latest.js';

/** Calls `tick` every `ms` while the page is visible, and at once when it
 *  comes back to the foreground. Returns the stop function. */
export function every(ms: number, tick: () => void) {
	const visible = () => {
		if (document.visibilityState === 'visible') tick();
	};
	const timer = setInterval(visible, ms);
	document.addEventListener('visibilitychange', visible);
	return () => {
		clearInterval(timer);
		document.removeEventListener('visibilitychange', visible);
	};
}

export class Poll<T> {
	value = $state.raw<T | null>(null);
	error = $state<string | null>(null);
	loading = $state(true);

	#loads = new Latest();

	constructor(
		private load: (signal: AbortSignal) => Promise<T>,
		private everyMs = 30_000
	) {}

	async refresh() {
		const current = this.#loads.begin();
		try {
			const value = await this.load(current.signal);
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
		const stop = every(this.everyMs, () => void this.refresh());
		return () => {
			stop();
			this.#loads.cancel();
		};
	};
}
