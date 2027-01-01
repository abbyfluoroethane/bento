// Orders overlapping loads. Two requests can answer in the opposite order to
// the one they were sent in: a slow poll after a fast one, or a poll sent
// before a change that answers after it. Only the newest may be shown.

export class Latest {
	#newest = 0;
	#abort: AbortController | null = null;

	/** Starts a load and cancels the one before it. The result says whether
	 *  this load is still the newest, and carries the signal for its request. */
	begin(): (() => boolean) & { signal: AbortSignal } {
		this.#abort?.abort();
		this.#abort = new AbortController();
		const mine = ++this.#newest;
		return Object.assign(() => mine === this.#newest, { signal: this.#abort.signal });
	}

	/** Makes every load in flight stale, because newer data is already here. */
	supersede() {
		this.#newest++;
	}

	/** Drops every load in flight: nobody is waiting for it any more. */
	cancel() {
		this.supersede();
		this.#abort?.abort();
	}
}
