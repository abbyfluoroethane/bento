<script lang="ts">
	// Who else can open this VM: its terminal, ssh, and a private website
	// (SPEC 18.1 `share`).
	import UserPlusIcon from 'phosphor-svelte/lib/UserPlus';
	import UsersIcon from 'phosphor-svelte/lib/Users';
	import { toast } from 'svelte-sonner';
	import Section from '#lib/components/section.svelte';
	import * as Item from '#lib/components/ui/item/index.js';
	import * as Empty from '#lib/components/ui/empty/index.js';
	import * as Avatar from '#lib/components/ui/avatar/index.js';
	import * as InputGroup from '#lib/components/ui/input-group/index.js';
	import { Button } from '#lib/components/ui/button/index.js';
	import { Skeleton } from '#lib/components/ui/skeleton/index.js';
	import { Spinner } from '#lib/components/ui/spinner/index.js';
	import ConfirmDialog from '#lib/components/confirm-dialog.svelte';
	import ErrorAlert from '#lib/components/error-alert.svelte';
	import { api, message, type Share } from '#lib/api.js';
	import { ago } from '#lib/format.js';
	import { useVm } from '#lib/vm.svelte.js';

	const vmPage = useVm();
	const vm = $derived(vmPage.vm!);

	let shares = $state<Share[] | null>(null);
	let error = $state<string | null>(null);
	let user = $state('');
	let busy = $state(false);
	let revoking = $state<string | null>(null);

	async function load() {
		try {
			shares = await api.shares(vmPage.uuid);
			error = null;
		} catch (e) {
			error = message(e);
		}
	}
	void load();

	async function add(event: SubmitEvent) {
		event.preventDefault();
		busy = true;
		try {
			await api.addShare(vm.uuid, user.trim());
			toast.success(`Shared ${vm.name} with ${user.trim()}`);
			user = '';
			await load();
		} catch (e) {
			toast.error('Failed to share VM', { description: message(e) });
		} finally {
			busy = false;
		}
	}

	async function revoke(name: string) {
		await api.removeShare(vm.uuid, name);
		toast.success(`${name} no longer has access`);
		await load();
	}
</script>

<Section title="Sharing" side>
<div class="flex max-w-xl flex-col gap-4">
<form onsubmit={add}>
			<InputGroup.Root>
				<InputGroup.Input bind:value={user} placeholder="User name" aria-label="User name" class="font-mono" autocomplete="off" />
				<InputGroup.Addon align="inline-end">
					<InputGroup.Button type="submit" variant="default" disabled={!user.trim() || busy}>
						{#if busy}<Spinner />{:else}<UserPlusIcon />{/if}
						Share
					</InputGroup.Button>
				</InputGroup.Addon>
			</InputGroup.Root>
		</form>
		{#if error}
			<ErrorAlert title="Failed to load shares" message={error} retry={load} />
		{:else if !shares}
			<Skeleton class="h-14 w-full" />
		{:else if shares.length === 0}
			<Empty.Root class="border border-dashed">
				<Empty.Header>
					<Empty.Media variant="icon"><UsersIcon /></Empty.Media>
					<Empty.Title>Not shared</Empty.Title>
					<Empty.Description>Only you have access to this VM.</Empty.Description>
				</Empty.Header>
			</Empty.Root>
		{:else}
			<Item.Group class="gap-2">
				{#each shares as share (share.user)}
					<Item.Root variant="outline" size="sm">
						<Item.Media>
							<Avatar.Root class="size-8"><Avatar.Fallback>{share.user.slice(0, 2).toUpperCase()}</Avatar.Fallback></Avatar.Root>
						</Item.Media>
						<Item.Content>
							<Item.Title class="font-mono">{share.user}</Item.Title>
							{#if share.created_at}<Item.Description>shared {ago(share.created_at)}</Item.Description>{/if}
						</Item.Content>
						<Item.Actions>
							<Button size="sm" variant="outline" onclick={() => (revoking = share.user)}>Remove</Button>
						</Item.Actions>
					</Item.Root>
				{/each}
			</Item.Group>
		{/if}
</div>
</Section>

<ConfirmDialog
	destructive
	bind:open={
		() => revoking !== null,
		(open) => {
			if (!open) revoking = null;
		}
	}
	title="Remove {revoking}'s access to {vm.name}?"
	action="Remove access"
	onConfirm={async () => {
		if (!revoking) return;
		await revoke(revoking).catch((e) => toast.error('Failed to remove access', { description: message(e) }));
	}}
>
	{#snippet description()}
		Any terminal sessions <span class="font-mono">{revoking}</span> has open will be closed within
		30 seconds.
	{/snippet}
</ConfirmDialog>
