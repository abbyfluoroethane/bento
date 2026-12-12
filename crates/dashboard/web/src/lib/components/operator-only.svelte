<script lang="ts">
	// Operator pages (SPEC 19.6). The server refuses others with 403; this
	// says so before the request.
	import ShieldIcon from 'phosphor-svelte/lib/Shield';
	import * as Empty from '#lib/components/ui/empty/index.js';
	import { Skeleton } from '#lib/components/ui/skeleton/index.js';
	import { session } from '#lib/session.svelte.js';
	import type { Snippet } from 'svelte';

	let { children }: { children: Snippet } = $props();
</script>

{#if !session.me}
	<div class="p-6"><Skeleton class="h-48 w-full" /></div>
{:else if !session.me.operator}
	<div class="flex flex-1 items-center justify-center p-6">
		<Empty.Root>
			<Empty.Header>
				<Empty.Media variant="icon"><ShieldIcon /></Empty.Media>
				<Empty.Title>Operators only</Empty.Title>
				<Empty.Description>This page is only available to operators.</Empty.Description>
			</Empty.Header>
		</Empty.Root>
	</div>
{:else}
	{@render children()}
{/if}
