<script lang="ts">
	// Power and delete: the actions that interrupt a VM or end it.
	import PlayIcon from 'phosphor-svelte/lib/Play';
	import SquareIcon from 'phosphor-svelte/lib/Square';
	import RotateCwIcon from 'phosphor-svelte/lib/ArrowClockwise';
	import TrashIcon from 'phosphor-svelte/lib/Trash';
	import { Button } from '#lib/components/ui/button/index.js';
	import Section from '#lib/components/section.svelte';
	import ConfirmDialog from '#lib/components/confirm-dialog.svelte';
	import { power, remove } from '#lib/actions.js';
	import { useVm } from '#lib/vm.svelte.js';

	const vmPage = useVm();
	const vm = $derived(vmPage.vm!);
	let confirm = $state(false);
</script>

<Section title="Power" side>
	<div class="flex flex-wrap gap-2">
		<Button variant="outline" disabled={vm.state !== 'stopped'} onclick={() => power(vm, 'start')}>
			<PlayIcon /> Start
		</Button>
		<Button variant="outline" disabled={vm.state === 'stopped'} onclick={() => power(vm, 'stop')}>
			<SquareIcon /> Stop
		</Button>
		<Button variant="outline" disabled={vm.state !== 'running'} onclick={() => power(vm, 'restart')}>
			<RotateCwIcon /> Restart
		</Button>
	</div>
</Section>

{#if vmPage.owner}
<Section title="Delete" side>
	<div>
		<Button variant="destructive" onclick={() => (confirm = true)}><TrashIcon /> Delete {vm.name}</Button>
	</div>
</Section>
{/if}

<ConfirmDialog destructive bind:open={confirm} title="Delete {vm.name}?" action="Delete VM" typeToConfirm={vm.name} onConfirm={() => remove(vm)}>
	{#snippet description()}
		<span class="font-mono">{vm.name}</span> and its disk will be permanently deleted. This cannot
		be undone.
	{/snippet}
</ConfirmDialog>
