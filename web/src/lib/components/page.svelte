<script lang="ts">
	// The body of a page: one padded column whose sections are divided by
	// rules. `narrow` keeps a form readable.
	import type { Snippet } from 'svelte';
	import { cn } from '#lib/utils.js';

	let { children, narrow = false }: { children: Snippet; narrow?: boolean } = $props();
</script>

<div class={cn('flex flex-col divide-y px-4 py-6 lg:px-6', narrow && 'mx-auto w-full max-w-3xl')}>
	{@render children()}
</div>
