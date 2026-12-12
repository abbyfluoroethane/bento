<script lang="ts">
	// A small marker for a VM's observed state. It is never the only sign of
	// the state: a label always goes with it (SPEC 17.2).
	import type { State } from '#lib/api.js';
	import { cn } from '#lib/utils.js';

	let { state, class: className }: { state: State; class?: string } = $props();

	const tone: Record<State, string> = {
		running: 'bg-green-500',
		starting: 'bg-amber-500 animate-pulse',
		provisioning: 'bg-amber-500 animate-pulse',
		stopped: 'bg-muted-foreground/50'
	};
</script>

<span class={cn('inline-block size-2 shrink-0 rounded-full', tone[state], className)} aria-hidden="true"
></span>
