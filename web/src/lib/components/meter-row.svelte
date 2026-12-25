<script lang="ts" module>
	/** The grid a list of meter rows sits in: name and bar, and on a wide
	 *  page the figures beside the bar. Put this class on the parent. */
	export const meterGrid = 'grid grid-cols-[4.5rem_1fr] gap-y-3 @2xl/main:grid-cols-[4.5rem_1fr_auto_auto]';
</script>

<script lang="ts">
	// One ratio as a row: its name, a bar, and the figures. Rows in a list
	// share one grid, so the bars line up and compare. On a wide page the
	// figures sit beside the bar; on a narrow one they drop under it, so the
	// bar keeps its length. Past the limit the last figure names the amount
	// over, in the same color as that part of the bar.
	import UsageBar from './usage-bar.svelte';

	let {
		label,
		used,
		total,
		format
	}: { label: string; used: number; total: number; format: (value: number) => string } = $props();

	const over = $derived(total > 0 && used > total);
	const share = $derived(total > 0 ? Math.round((used / total) * 100) : 0);
</script>

<div class="col-span-full grid grid-cols-subgrid items-center gap-x-4 gap-y-1 text-xs">
	<span class="text-sm font-medium">{label}</span>
	<UsageBar {used} {total} {label} />
	<div class="col-start-2 flex justify-between gap-3 @2xl/main:contents">
		<span class="tabular-nums @2xl/main:text-right">
			{format(used)} <span class="text-muted-foreground">of {format(total)}</span>
		</span>
		<span
			class="min-w-10 text-right tabular-nums {over ? 'font-medium text-destructive' : 'text-muted-foreground'}"
		>
			{#if over}{format(used - total)} over{:else}{share}%{/if}
		</span>
	</div>
</div>
