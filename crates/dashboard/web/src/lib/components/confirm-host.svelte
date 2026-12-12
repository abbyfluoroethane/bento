<script lang="ts">
	// Shows the question asked through `confirm.ask`. Mounted once, in the
	// root layout.
	import ConfirmDialog from './confirm-dialog.svelte';
	import { confirm } from '#lib/confirm.svelte.js';

	// Keep the last question while the dialog closes, so its text does not
	// vanish during the animation.
	let shown = $state(confirm.question);
	$effect(() => {
		if (confirm.question) shown = confirm.question;
	});
</script>

{#if shown}
	<ConfirmDialog
		bind:open={
			() => confirm.question !== null,
			(open) => {
				if (!open) confirm.question = null;
			}
		}
		title={shown.title}
		action={shown.action}
		destructive={shown.destructive}
		onConfirm={shown.run}
	>
		{#snippet description()}{shown?.body}{/snippet}
	</ConfirmDialog>
{/if}
