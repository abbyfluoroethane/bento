// Orders overlapping loads. Two requests can answer in the opposite order to
// the one they were sent in: a slow poll after a fast one, or a poll sent
// before a change that answers after it. Only the newest may be shown.

export class Latest {
	#newest = 0;

	/** Starts a load. The result says whether it is still the newest. */
	begin(): () => boolean {
		const mine = ++this.#newest;
		return () => mine === this.#newest;
	}

	/** Makes every load in flight stale, because newer data is already here. */
	supersede() {
		this.#newest++;
	}
}
