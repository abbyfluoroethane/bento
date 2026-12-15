<script lang="ts">
	// Who else can use this VM, and how much (SPEC 13.6): every account at
	// once, and people one by one. Only the owner sees this tab.
	import UserPlusIcon from 'phosphor-svelte/lib/UserPlus';
	import UsersThreeIcon from 'phosphor-svelte/lib/UsersThree';
	import { toast } from 'svelte-sonner';
	import Section from '#lib/components/section.svelte';
	import * as Avatar from '#lib/components/ui/avatar/index.js';
	import { Button } from '#lib/components/ui/button/index.js';
	import { Skeleton } from '#lib/components/ui/skeleton/index.js';
	import { Spinner } from '#lib/components/ui/spinner/index.js';
	import ConfirmDialog from '#lib/components/confirm-dialog.svelte';
	import ErrorAlert from '#lib/components/error-alert.svelte';
	import LevelSelect from '#lib/components/level-select.svelte';
	import UserCombobox from '#lib/components/user-combobox.svelte';
	import { api, message, type Access, type Shares } from '#lib/api.js';
	import { levelPhrase } from '#lib/levels.js';
	import { confirm } from '#lib/confirm.svelte.js';
	import { session } from '#lib/session.svelte.js';
	import { useVm } from '#lib/vm.svelte.js';

	const vmPage = useVm();
	const vm = $derived(vmPage.vm!);

	let shares = $state<Shares | null>(null);
	let names = $state<string[] | null>(null);
	let error = $state<string | null>(null);
	let user = $state('');
	let level = $state<Access>('connect');
	let busy = $state(false);
	let revoking = $state<string | null>(null);

	async function load() {
		try {
			[shares, names] = await Promise.all([api.shares(vmPage.uuid), api.userNames()]);
			error = null;
		} catch (e) {
			error = message(e);
		}
	}
	void load();

	// Everyone but the owner and the people who already have a share.
	const candidates = $derived(
		(names ?? []).filter(
			(name) => name !== session.me?.user.name && !shares?.users.some((share) => share.user === name)
		)
	);

	async function add(event: SubmitEvent) {
		event.preventDefault();
		if (!user) return;
		busy = true;
		try {
			await api.addShare(vm.uuid, user, level);
			toast.success(`${user} ${levelPhrase(level)} ${vm.name}`);
			user = '';
			await load();
		} catch (e) {
			toast.error('Failed to share VM', { description: message(e) });
		} finally {
			busy = false;
		}
	}

	async function change(name: string, next: Access | null) {
		if (!next) return;
		try {
			await api.addShare(vm.uuid, name, next);
			toast.success(`${name} ${levelPhrase(next)} ${vm.name}`);
		} catch (e) {
			toast.error('Failed to change access', { description: message(e) });
		}
		await load();
	}

	// Sharing with every account is broad, so it asks first.
	function changeEveryone(next: Access | null) {
		const apply = async () => {
			try {
				await api.setEveryone(vm.uuid, next);
				toast.success(next ? `Everyone ${levelPhrase(next)} ${vm.name}` : `${vm.name} is no longer shared with everyone`);
			} catch (e) {
				toast.error('Failed to change access', { description: message(e) });
			}
			await load();
		};
		if (!next) return void apply();
		confirm.ask({
			title: `Share ${vm.name} with everyone?`,
			body: `Every user on this Bento ${levelPhrase(next)} this VM.`,
			action: 'Share',
			run: apply
		});
	}

	async function revoke(name: string) {
		await api.removeShare(vm.uuid, name);
		toast.success(`${name} no longer has access`);
		await load();
	}
</script>

{#if error}
	<div class="pb-6"><ErrorAlert title="Failed to load shares" message={error} retry={load} /></div>
{/if}

<Section title="People" side>
	<div class="flex max-w-2xl flex-col gap-3">
		<form onsubmit={add} class="flex flex-wrap items-center gap-2">
			<UserCombobox bind:value={user} names={candidates} loading={names === null} />
			<LevelSelect value={level} onChange={(next) => next && (level = next)} label="Access level" />
			<Button type="submit" disabled={!user || busy}>
				{#if busy}<Spinner />{:else}<UserPlusIcon />{/if}
				Share
			</Button>
		</form>
		<!-- Everyone with access in one list, the owner first, as a share
		     dialog shows it. Each person's menu changes or removes their
		     access. -->
		<ul class="flex flex-col divide-y border text-sm">
			<li class="flex items-center gap-3 px-3 py-2">
				<Avatar.Root class="size-7"><Avatar.Fallback>{vm.owner.slice(0, 2).toUpperCase()}</Avatar.Fallback></Avatar.Root>
				<span class="min-w-0 flex-1 truncate">
					<span class="font-mono">{vm.owner}</span>
					<span class="text-muted-foreground">(you)</span>
				</span>
				<span class="px-2.5 text-xs text-muted-foreground">Owner</span>
			</li>
			{#if !shares}
				<li class="px-3 py-2"><Skeleton class="h-7 w-full" /></li>
			{:else}
				{#each shares.users as share (share.user)}
					<li class="flex items-center gap-3 px-3 py-2">
						<Avatar.Root class="size-7"><Avatar.Fallback>{share.user.slice(0, 2).toUpperCase()}</Avatar.Fallback></Avatar.Root>
						<span class="min-w-0 flex-1 truncate font-mono">{share.user}</span>
						<LevelSelect
							value={share.level}
							onChange={(next) => change(share.user, next)}
							onRemove={() => (revoking = share.user)}
							label="Access for {share.user}"
						/>
					</li>
				{/each}
			{/if}
		</ul>
	</div>
</Section>

<Section title="General access" side>
	<div class="flex max-w-2xl flex-col gap-2">
		<div class="flex items-center gap-3 border px-3 py-2 text-sm">
			<span class="flex size-7 shrink-0 items-center justify-center bg-muted"><UsersThreeIcon class="size-4" /></span>
			<div class="flex min-w-0 flex-1 flex-col">
				<span class="font-medium">Everyone on this Bento</span>
				<span class="text-xs text-muted-foreground">
					{#if !shares}
						&nbsp;
					{:else if shares.everyone}
						Every user {levelPhrase(shares.everyone)} this VM.
					{:else}
						Only the people above have access.
					{/if}
				</span>
			</div>
			{#if shares}
				<LevelSelect value={shares.everyone} onChange={changeEveryone} none="No access" label="Access for everyone" />
			{:else}
				<Skeleton class="h-8 w-36" />
			{/if}
		</div>
		<!-- Visit access is about the website, so say when the website's own
		     setting makes it moot. -->
		{#if vm.visibility === 'off'}
			<p class="text-xs text-muted-foreground">
				The website is off, so visit access has no effect.
				<a href="/vm/{vm.uuid}/settings" class="underline underline-offset-2">Change visibility</a>
			</p>
		{:else if vm.visibility === 'public'}
			<p class="text-xs text-muted-foreground">
				The website is public, so anyone can open it without a share.
				<a href="/vm/{vm.uuid}/settings" class="underline underline-offset-2">Change visibility</a>
			</p>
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
