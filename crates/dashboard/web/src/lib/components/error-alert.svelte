<script lang="ts">
	// A failed load: it names the failure and offers a retry (SPEC 17.4).
	import CircleAlertIcon from 'phosphor-svelte/lib/WarningCircle';
	import * as Alert from '#lib/components/ui/alert/index.js';
	import { Button } from '#lib/components/ui/button/index.js';

	let {
		title = 'Could not load this',
		message,
		retry
	}: { title?: string; message: string; retry?: () => void } = $props();
</script>

<Alert.Root variant="destructive">
	<CircleAlertIcon />
	<Alert.Title>{title}</Alert.Title>
	<Alert.Description>{message}</Alert.Description>
	{#if retry}
		<Alert.Action>
			<Button size="sm" variant="outline" onclick={retry}>Try again</Button>
		</Alert.Action>
	{/if}
</Alert.Root>
