<script lang="ts">
	// The VM header and tabs. A link to another VM keeps this layout, so the
	// shell is keyed on the UUID: each VM gets its own state and context.
	import type { Snippet } from 'svelte';
	import { page } from '$app/state';
	import { goto } from '$app/navigation';
	import ServerOffIcon from 'phosphor-svelte/lib/CloudSlash';
	import * as Tabs from '#lib/components/ui/tabs/index.js';
	import * as Empty from '#lib/components/ui/empty/index.js';
	import { Button } from '#lib/components/ui/button/index.js';
	import { Badge } from '#lib/components/ui/badge/index.js';
	import { Skeleton } from '#lib/components/ui/skeleton/index.js';
	import StateBadge from '#lib/components/state-badge.svelte';
	import * as Alert from '#lib/components/ui/alert/index.js';
	import WarningIcon from 'phosphor-svelte/lib/Warning';
	import ErrorAlert from '#lib/components/error-alert.svelte';
	import { power } from '#lib/actions.js';
	import { powerNote } from '#lib/power-note.js';
	import { VmPage, provideVm } from '#lib/vm.svelte.js';
	import { setCrumbs } from '#lib/crumbs.svelte.js';

	let { uuid, children }: { uuid: string; children: Snippet } = $props();

	// svelte-ignore state_referenced_locally
	const vmPage = new VmPage(uuid);
	provideVm(vmPage);
	$effect(vmPage.start);

	const vm = $derived(vmPage.vm);
	const note = $derived(vm && powerNote(vm));
	const base = $derived(`/vm/${uuid}`);
	const tab = $derived(page.url.pathname.slice(base.length).replace(/^\//, '') || 'overview');

	const tabs = [
		// `needs` is what the viewer must hold to see the tab (SPEC 13.6):
		// anyone who can see the VM, a manager, or the owner alone.
		{ id: 'overview', label: 'Overview', needs: 'connect' },
		{ id: 'terminal', label: 'Terminal', needs: 'connect' },
		{ id: 'settings', label: 'Settings', needs: 'manage' },
		{ id: 'sharing', label: 'Sharing', needs: 'owner' },
		{ id: 'danger', label: 'Danger zone', needs: 'manage' }
	];

	$effect(() => {
		const tabLabel = tabs.find((t) => t.id === tab)?.label ?? 'Overview';
		// On the VM's own Overview tab the trail ends at its name, so the
		// word "Overview" is not there twice.
		setCrumbs(
			{ label: 'Overview', href: '/' },
			{ label: vm?.name ?? '…', href: base, mono: true },
			...(tab === 'overview' ? [] : [{ label: tabLabel }])
		);
	});
</script>

{#if vmPage.missing}
	<div class="flex flex-1 items-center justify-center p-6">
		<Empty.Root>
			<Empty.Header>
				<Empty.Media variant="icon"><ServerOffIcon /></Empty.Media>
				<Empty.Title>VM not found</Empty.Title>
				<Empty.Description>This VM may have been deleted, or you may not have access to it.</Empty.Description>
			</Empty.Header>
			<Empty.Content><Button href="/">Go to Overview</Button></Empty.Content>
		</Empty.Root>
	</div>
{:else}
	<Tabs.Root
		value={tab}
		onValueChange={(next) => goto(next === 'overview' ? base : `${base}/${next}`)}
		class="gap-6 px-4 py-6 lg:px-6"
	>
		<div class="flex flex-wrap items-center justify-between gap-x-6 gap-y-3">
			{#if vm}
				<div class="flex flex-wrap items-center gap-3">
					<h1 class="font-mono text-2xl font-semibold">{vm.name}</h1>
					<StateBadge state={vm.state} />
					{#if vm.shared_with_me}
						<Badge variant="secondary">
							shared by {vm.owner} · {vm.access === 'manage' ? 'can manage' : 'can connect'}
						</Badge>
					{/if}
				</div>
			{:else}
				<Skeleton class="h-8 w-48" />
			{/if}
			<div class="max-w-full overflow-x-auto">
				<Tabs.List>
					{#each tabs.filter((t) => t.needs === 'connect' || (t.needs === 'manage' && vmPage.manage) || vmPage.owner) as t (t.id)}
						<Tabs.Trigger value={t.id}>
							{#snippet child({ props })}
								<a {...props} href={t.id === 'overview' ? base : `${base}/${t.id}`}>{t.label}</a>
							{/snippet}
						</Tabs.Trigger>
					{/each}
				</Tabs.List>
			</div>
		</div>
		{#if vmPage.error}
			<ErrorAlert title="Failed to load this VM" message={vmPage.error} retry={() => vmPage.refresh()} />
		{/if}
		{#if vm && note}
			<Alert.Root class="items-center">
				<WarningIcon />
				<Alert.Description class="flex flex-wrap items-center justify-between gap-3">
					{note.text}
					{#if vmPage.manage}
						<Button size="sm" variant="outline" class="capitalize" onclick={() => power(vm, note.action)}>
							{note.action}
						</Button>
					{/if}
				</Alert.Description>
			</Alert.Root>
		{/if}
		<div class="flex flex-col divide-y">
			{#if vm}
				{@render children()}
			{:else if !vmPage.error}
				<Skeleton class="h-64 w-full" />
			{/if}
		</div>
	</Tabs.Root>
{/if}
