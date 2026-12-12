<script lang="ts">
	// A destructive action asks first and names the VM (SPEC 17.4). With
	// `typeToConfirm`, the action stays off until the user types the name.
	import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js';
	import { Input } from '#lib/components/ui/input/index.js';
	import { Label } from '#lib/components/ui/label/index.js';
	import { Spinner } from '#lib/components/ui/spinner/index.js';
	import type { Snippet } from 'svelte';

	let {
		open = $bindable(false),
		title,
		description,
		action,
		typeToConfirm,
		destructive = false,
		onConfirm
	}: {
		open?: boolean;
		title: string;
		description: Snippet;
		action: string;
		typeToConfirm?: string;
		/** Red action button, for a delete or a removal. */
		destructive?: boolean;
		onConfirm: () => Promise<unknown>;
	} = $props();

	let typed = $state('');
	let busy = $state(false);
	const ready = $derived(!typeToConfirm || typed === typeToConfirm);

	$effect(() => {
		if (!open) typed = '';
	});

	async function confirm(event: Event) {
		event.preventDefault();
		if (!ready) return;
		busy = true;
		try {
			await onConfirm();
			open = false;
		} finally {
			busy = false;
		}
	}
</script>

<AlertDialog.Root bind:open>
	<AlertDialog.Content>
		<AlertDialog.Header>
			<AlertDialog.Title>{title}</AlertDialog.Title>
			<AlertDialog.Description>{@render description()}</AlertDialog.Description>
		</AlertDialog.Header>
		{#if typeToConfirm}
			<div class="grid gap-2">
				<Label for="confirm-name">Type <span class="font-mono">{typeToConfirm}</span> to confirm</Label>
				<Input id="confirm-name" bind:value={typed} autocomplete="off" class="font-mono" />
			</div>
		{/if}
		<AlertDialog.Footer>
			<AlertDialog.Cancel disabled={busy}>Cancel</AlertDialog.Cancel>
			<AlertDialog.Action variant={destructive ? 'destructive' : 'default'} disabled={!ready || busy} onclick={confirm}>
				{#if busy}<Spinner />{/if}
				{action}
			</AlertDialog.Action>
		</AlertDialog.Footer>
	</AlertDialog.Content>
</AlertDialog.Root>
