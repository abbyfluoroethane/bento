<script lang="ts">
	// One section of a page: a heading and a short description, then the
	// content. No frame. Sections in a `divide-y` column get a rule between
	// them, as in shadcn's settings forms. `side` puts the heading beside the
	// content on a wide page, for forms; the default stacks it, for tables
	// and charts.
	import type { Snippet } from 'svelte';
	import { cn } from '#lib/utils.js';

	let {
		title,
		description,
		side = false,
		actions,
		children,
		class: className
	}: {
		title: string;
		description?: Snippet | string;
		side?: boolean;
		actions?: Snippet;
		children: Snippet;
		class?: string;
	} = $props();
</script>

<section
	class={cn(
		'flex flex-col gap-4 py-6 first:pt-0 last:pb-0',
		side && '@4xl/main:grid @4xl/main:grid-cols-[16rem_minmax(0,1fr)] @4xl/main:gap-10',
		className
	)}
>
	<div class={cn('flex flex-wrap items-start justify-between gap-x-4 gap-y-2', side && '@4xl/main:block')}>
		<div class="flex min-w-0 flex-col gap-1">
			<h2 class="text-lg font-semibold">{title}</h2>
			{#if description}
				<p class="max-w-prose text-sm text-muted-foreground">
					{#if typeof description === 'string'}{description}{:else}{@render description()}{/if}
				</p>
			{/if}
		</div>
		{#if actions}
			<div class={cn('flex shrink-0 items-center gap-2', side && '@4xl/main:mt-3')}>{@render actions()}</div>
		{/if}
	</div>
	<div class="min-w-0">{@render children()}</div>
</section>
