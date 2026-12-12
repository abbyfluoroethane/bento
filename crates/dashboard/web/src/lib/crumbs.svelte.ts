// The header breadcrumb. Each page sets its own trail.

export interface Crumb {
	label: string;
	href?: string;
	/** A name a user types or copies, shown in the mono face (SPEC 17.3). */
	mono?: boolean;
}

class Crumbs {
	items = $state<Crumb[]>([]);
}

export const crumbs = new Crumbs();

/** Sets the trail and the document title. Call it from a page. */
export function setCrumbs(...items: Crumb[]) {
	crumbs.items = items;
	const last = items.at(-1)?.label;
	document.title = last ? `${last} · bento` : 'bento';
}
