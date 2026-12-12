<script lang="ts">
	import { Skeleton } from '#lib/components/ui/skeleton/index.js';
	import Page from '#lib/components/page.svelte';
	import Section from '#lib/components/section.svelte';
	import SectionCards from '#lib/components/section-cards.svelte';
	import MachineCard from '#lib/components/machine-card.svelte';
	import InstancesTable from '#lib/components/instances-table.svelte';
	import WindowSelect from '#lib/components/window-select.svelte';
	import ErrorAlert from '#lib/components/error-alert.svelte';
	import { api } from '#lib/api.js';
	import { Poll } from '#lib/poll.svelte.js';
	import { session } from '#lib/session.svelte.js';
	import { setCrumbs } from '#lib/crumbs.svelte.js';

	setCrumbs({ label: 'VMs' });

	let windowSeconds = $state(3600);
	const machines = new Poll(() => api.machines(windowSeconds));
	$effect(machines.start);
	$effect(() => {
		void windowSeconds;
		void machines.refresh();
	});

	const running = $derived(session.owned.filter((vm) => vm.state === 'running').length);
</script>

<Page>
	<section class="flex flex-col gap-6 pb-6">
		{#if session.error}
			<ErrorAlert title="Failed to load your VMs" message={session.error} retry={() => session.refresh()} />
		{/if}
		<SectionCards usage={session.usage} machines={machines.value} {running} />
		<InstancesTable instances={session.instances} loading={!session.loaded} />
	</section>

	<Section title="Machines" class="@container/card">
		{#snippet actions()}<WindowSelect bind:value={windowSeconds} />{/snippet}
		{#if machines.error}
			<ErrorAlert title="Failed to load machines" message={machines.error} retry={() => machines.refresh()} />
		{:else if machines.loading}
			<Skeleton class="h-48 w-full" />
		{:else if machines.value?.length === 0}
			<p class="text-sm text-muted-foreground">
				No machines have reported in yet. Data should appear within a minute of startup.
			</p>
		{:else}
			<div class="flex flex-col gap-10">
				{#each machines.value ?? [] as machine (machine.host_id)}
					<MachineCard {machine} />
				{/each}
			</div>
		{/if}
	</Section>
</Page>
