<script lang="ts">
	// Figures that are generated rather than measured must say so (SPEC 17.7).
	import FlaskIcon from 'phosphor-svelte/lib/Flask';
	import { Badge } from '#lib/components/ui/badge/index.js';
	import * as Tooltip from '#lib/components/ui/tooltip/index.js';

	let { show = true }: { show?: boolean } = $props();
</script>

{#if show}
	<Tooltip.Root>
		<Tooltip.Trigger>
			{#snippet child({ props })}
				<Badge {...props} variant="secondary"><FlaskIcon /> Sample data</Badge>
			{/snippet}
		</Tooltip.Trigger>
		<Tooltip.Content>This is placeholder data, not real measurements.</Tooltip.Content>
	</Tooltip.Root>
{/if}
