<script lang="ts">
	// One measure: its name, the reading now as the headline, what it is out
	// of, and then its chart or bar. The number leads; the plot is context.
	import type { Snippet } from 'svelte';

	let {
		label,
		value,
		of,
		children
	}: {
		label: string;
		/** The current reading, or null when there is none. */
		value: string | null;
		/** What the reading is measured against, such as "of 2 GiB". */
		of?: string;
		children?: Snippet;
	} = $props();
</script>

<div class="flex min-w-0 flex-col gap-3">
	<div class="flex flex-col gap-0.5">
		<h3 class="text-sm font-medium">{label}</h3>
		<div class="flex items-baseline gap-2">
			<span class="text-2xl font-semibold">{value ?? '—'}</span>
			{#if of}<span class="text-xs text-muted-foreground">{of}</span>{/if}
		</div>
	</div>
	{@render children?.()}
</div>
