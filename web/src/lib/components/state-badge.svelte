<script lang="ts">
	// The observed state as a badge, in the style of the dashboard block's
	// status cell: an icon and the word.
	import CircleCheckIcon from 'phosphor-svelte/lib/CheckCircle';
	import CircleStopIcon from 'phosphor-svelte/lib/StopCircle';
	import LoaderIcon from 'phosphor-svelte/lib/CircleNotch';
	import { Badge } from '#lib/components/ui/badge/index.js';
	import type { State } from '#lib/api.js';

	let { state }: { state: State } = $props();
</script>

<Badge variant="outline" class="px-1.5 text-muted-foreground">
	{#if state === 'running'}
		<CircleCheckIcon class="text-green-600 dark:text-green-400" />
	{:else if state === 'stopped'}
		<CircleStopIcon />
	{:else}
		<LoaderIcon class="animate-spin" />
	{/if}
	{state}
</Badge>
