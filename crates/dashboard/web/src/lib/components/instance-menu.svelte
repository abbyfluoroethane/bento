<script lang="ts">
	// A VM's actions, from the dashboard block's row-actions menu. Owners get
	// power, settings, and delete; a share gets what a share can do.
	import EllipsisVerticalIcon from 'phosphor-svelte/lib/DotsThreeVertical';
	import PlayIcon from 'phosphor-svelte/lib/Play';
	import SquareIcon from 'phosphor-svelte/lib/Square';
	import RotateCwIcon from 'phosphor-svelte/lib/ArrowClockwise';
	import TerminalIcon from 'phosphor-svelte/lib/TerminalWindow';
	import CopyIcon from 'phosphor-svelte/lib/Copy';
	import ExternalLinkIcon from 'phosphor-svelte/lib/ArrowSquareOut';
	import SettingsIcon from 'phosphor-svelte/lib/Gear';
	import TrashIcon from 'phosphor-svelte/lib/Trash';
	import * as DropdownMenu from '#lib/components/ui/dropdown-menu/index.js';
	import { Button } from '#lib/components/ui/button/index.js';
	import ConfirmDialog from './confirm-dialog.svelte';
	import { power, remove } from '#lib/actions.js';
	import { copyText } from '#lib/format.js';
	import { session } from '#lib/session.svelte.js';
	import type { Instance } from '#lib/api.js';
	import { toast } from 'svelte-sonner';

	let { vm }: { vm: Instance } = $props();
	let confirmDelete = $state(false);
	// Power and settings need manage; delete needs the owner (SPEC 13.6).
	const owner = $derived(vm.access === 'owner');
	const manage = $derived(owner || vm.access === 'manage');

	async function copySsh() {
		if (await copyText(session.ssh(vm.name))) toast.success('SSH command copied');
	}
</script>

<DropdownMenu.Root>
	<DropdownMenu.Trigger class="flex size-8 text-muted-foreground data-[state=open]:bg-muted">
		{#snippet child({ props })}
			<Button variant="ghost" size="icon" {...props}>
				<EllipsisVerticalIcon />
				<span class="sr-only">Actions for {vm.name}</span>
			</Button>
		{/snippet}
	</DropdownMenu.Trigger>
	<DropdownMenu.Content align="end" class="w-48">
		{#if manage}
			{#if vm.state === 'stopped'}
				<DropdownMenu.Item onSelect={() => power(vm, 'start')}><PlayIcon /> Start</DropdownMenu.Item>
			{:else}
				<DropdownMenu.Item onSelect={() => power(vm, 'stop')}><SquareIcon /> Stop</DropdownMenu.Item>
				<DropdownMenu.Item onSelect={() => power(vm, 'restart')} disabled={vm.state !== 'running'}>
					<RotateCwIcon /> Restart
				</DropdownMenu.Item>
			{/if}
			<DropdownMenu.Separator />
		{/if}
		<DropdownMenu.Item>
			{#snippet child({ props })}
				<a href="/vm/{vm.uuid}/terminal" {...props}><TerminalIcon /> Terminal</a>
			{/snippet}
		</DropdownMenu.Item>
		<DropdownMenu.Item onSelect={copySsh}><CopyIcon /> Copy ssh command</DropdownMenu.Item>
		{#if vm.visibility !== 'off'}
			<DropdownMenu.Item>
				{#snippet child({ props })}
					<a href={session.url(vm.name)} target="_blank" rel="noopener" {...props}>
						<ExternalLinkIcon /> Open website
					</a>
				{/snippet}
			</DropdownMenu.Item>
		{/if}
		{#if manage}
			<DropdownMenu.Item>
				{#snippet child({ props })}
					<a href="/vm/{vm.uuid}/settings" {...props}><SettingsIcon /> Settings</a>
				{/snippet}
			</DropdownMenu.Item>
			{/if}
		{#if owner}
			<DropdownMenu.Separator />
			<DropdownMenu.Item variant="destructive" onSelect={() => (confirmDelete = true)}>
				<TrashIcon /> Delete
			</DropdownMenu.Item>
		{/if}
	</DropdownMenu.Content>
</DropdownMenu.Root>

<ConfirmDialog
	destructive
	bind:open={confirmDelete}
	title="Delete {vm.name}?"
	action="Delete VM"
	typeToConfirm={vm.name}
	onConfirm={() => remove(vm)}
>
	{#snippet description()}
		<span class="font-mono">{vm.name}</span> and its disk will be permanently deleted. This cannot
		be undone.
	{/snippet}
</ConfirmDialog>
