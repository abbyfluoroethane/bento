// Display helpers. Sizes use binary units, as the API does.

export function mib(value: number): string {
	if (value >= 1024) {
		const gib = value / 1024;
		return `${Number.isInteger(gib) ? gib : gib.toFixed(1)} GiB`;
	}
	return `${Math.round(value)} MiB`;
}

export function gib(value: number): string {
	return `${Number.isInteger(value) ? value : value.toFixed(1)} GiB`;
}

export function pct(value: number): string {
	return `${Math.round(value)}%`;
}

/** "3 minutes ago", or "never" for the empty string the API sends. */
export function ago(rfc3339: string): string {
	if (!rfc3339) return 'never';
	const then = Date.parse(rfc3339);
	if (Number.isNaN(then)) return rfc3339;
	const seconds = Math.round((Date.now() - then) / 1000);
	const rtf = new Intl.RelativeTimeFormat(undefined, { numeric: 'auto' });
	const steps: [number, Intl.RelativeTimeFormatUnit][] = [
		[60, 'second'],
		[60, 'minute'],
		[24, 'hour'],
		[30, 'day'],
		[12, 'month'],
		[Infinity, 'year']
	];
	let amount = seconds;
	for (const [size, unit] of steps) {
		if (Math.abs(amount) < size) return rtf.format(-amount, unit);
		amount = Math.round(amount / size);
	}
	return rfc3339;
}

export function date(rfc3339: string): string {
	if (!rfc3339) return '';
	return new Date(rfc3339).toLocaleString(undefined, { dateStyle: 'medium', timeStyle: 'short' });
}

/** Copies text and says whether it worked. */
export async function copyText(text: string): Promise<boolean> {
	try {
		await navigator.clipboard.writeText(text);
		return true;
	} catch {
		return false;
	}
}

/** The DNS-label rule of `bento_types::valid_name`. */
export const NAME_PATTERN = /^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$/;

/** A chart tick in GiB: "0", "8", "1.5". The axis label carries the unit once. */
export function gibTick(value: number): string {
	return `${Number.isInteger(value) ? value : value.toFixed(1)} GiB`;
}

/** The last reading of a series, or null when it has none. */
export function latest(series: { value: number[] }): number | null {
	return series.value.length ? series.value[series.value.length - 1] : null;
}
