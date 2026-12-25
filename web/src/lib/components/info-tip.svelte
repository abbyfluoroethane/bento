<script lang="ts">
	// An info icon beside a label. Its text shows on hover and on keyboard
	// focus, so the detail stays out of the form until someone asks for it.
	import InfoIcon from 'phosphor-svelte/lib/Info';
	import * as Tooltip from '#lib/components/ui/tooltip/index.js';

	let { text, label }: { text: string; label: string } = $props();
</script>

<Tooltip.Root>
	<Tooltip.Trigger
		type="button"
		class="rounded-full text-muted-foreground outline-none hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring"
		aria-label="About {label}"
	>
		<InfoIcon class="size-4" />
	</Tooltip.Trigger>
	<Tooltip.Content class="max-w-64">{text}</Tooltip.Content>
</Tooltip.Root>
