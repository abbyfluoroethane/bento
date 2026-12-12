<script lang="ts">
	// A ratio against a limit, as a thin bar: the fill in the series hue on a
	// lighter track of the same hue.
	//
	// Past the limit the bar splits, as the earlier dashboard's did: the
	// whole bar is what was asked for, the first segment is what the limit
	// covers, and the rest, in the destructive color, is the amount over. A
	// 2px gap in the surface color separates the two.
	let { used, total, label }: { used: number; total: number; label: string } = $props();

	const over = $derived(total > 0 && used > total);
	const ratio = $derived(total > 0 ? Math.min(used / total, 1) * 100 : 0);
	// When over, the share of the bar the limit covers.
	const covered = $derived(over ? (total / used) * 100 : 100);
</script>

<div
	class="flex h-2 w-full gap-0.5 {over ? '' : 'bg-series/20'}"
	role="meter"
	aria-label={label}
	aria-valuemin={0}
	aria-valuemax={total}
	aria-valuenow={used}
>
	{#if over}
		<div class="h-full bg-series" style="width: {covered}%"></div>
		<div class="h-full flex-1 bg-destructive"></div>
	{:else}
		<div class="h-full bg-series" style="width: {ratio}%"></div>
	{/if}
</div>
