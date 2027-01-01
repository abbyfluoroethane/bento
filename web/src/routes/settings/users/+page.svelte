<script lang="ts">
	// Every account and what it holds. There are no per-user limits
	// (issue #22); a figure stands against one machine only when there is
	// one.
	import Page from '#lib/components/page.svelte';
	import Section from '#lib/components/section.svelte';
	import * as Table from '#lib/components/ui/table/index.js';
	import * as InputGroup from '#lib/components/ui/input-group/index.js';
	import { Badge } from '#lib/components/ui/badge/index.js';
	import { Skeleton } from '#lib/components/ui/skeleton/index.js';
	import SearchIcon from 'phosphor-svelte/lib/MagnifyingGlass';
	import OperatorOnly from '#lib/components/operator-only.svelte';
	import SampleBadge from '#lib/components/sample-badge.svelte';
	import ErrorAlert from '#lib/components/error-alert.svelte';
	import { api } from '#lib/api.js';
	import { Poll } from '#lib/poll.svelte.js';
	import { gib, mib, pct } from '#lib/format.js';
	import { setCrumbs } from '#lib/crumbs.svelte.js';
	import { session } from '#lib/session.svelte.js';

	setCrumbs({ label: 'Settings', href: '/settings' }, { label: 'Users' });

	const users = new Poll((signal) => api.users(signal), 30_000);
	const isOperator = $derived(Boolean(session.me?.operator));
	$effect(() => (isOperator ? users.start() : undefined));
	let search = $state('');

	const rows = $derived.by(() => {
		const q = search.trim().toLowerCase();
		return (users.value ?? []).filter(
			(u) => !q || u.name.includes(q) || u.email.toLowerCase().includes(q)
		);
	});
	const placeholder = $derived((users.value ?? []).some((u) => u.placeholder));
</script>

<OperatorOnly>
	<Page>
		<Section title="Users">
	{#snippet actions()}<SampleBadge show={placeholder} />
					<InputGroup.Root class="h-8 w-48">
						<InputGroup.Input placeholder="Filter users…" bind:value={search} aria-label="Filter users" />
						<InputGroup.Addon><SearchIcon /></InputGroup.Addon>
					</InputGroup.Root>{/snippet}
{#if users.error}
					<ErrorAlert title="Failed to load users" message={users.error} retry={() => users.refresh()} />
				{:else if users.loading}
					<Skeleton class="h-32 w-full" />
				{:else}
					<div class="overflow-hidden rounded-lg border">
						<Table.Root>
							<Table.Header class="bg-muted">
								<Table.Row>
									<Table.Head>User</Table.Head>
									<Table.Head class="text-right">VMs</Table.Head>
									<Table.Head class="text-right">vCPU</Table.Head>
									<Table.Head class="text-right">Memory</Table.Head>
									<Table.Head class="text-right">Disk</Table.Head>
									<Table.Head class="text-right">CPU usage</Table.Head>
									<Table.Head class="text-right">Memory used</Table.Head>
									<Table.Head class="text-right">Storage used</Table.Head>
								</Table.Row>
							</Table.Header>
							<Table.Body>
								{#each rows as user (user.name)}
									<Table.Row>
										<Table.Cell>
											<div class="flex items-center gap-2">
												<span class="font-mono font-medium">{user.name}</span>
												{#if user.operator}<Badge variant="secondary">operator</Badge>{/if}
											</div>
											<div class="text-xs text-muted-foreground">{user.email}</div>
										</Table.Cell>
										<Table.Cell class="text-right font-mono tabular-nums">{user.provisioned.instances}</Table.Cell>
										<Table.Cell class="text-right font-mono tabular-nums">{user.provisioned.vcpu}</Table.Cell>
										<Table.Cell class="text-right font-mono tabular-nums">{mib(user.provisioned.memory_mib)}</Table.Cell>
										<Table.Cell class="text-right font-mono tabular-nums">{gib(user.provisioned.disk_gib)}</Table.Cell>
										<Table.Cell class="text-right font-mono tabular-nums">{pct(user.cpu_pct)}</Table.Cell>
										<Table.Cell class="text-right font-mono tabular-nums">{mib(user.memory_used_mib)}</Table.Cell>
										<Table.Cell class="text-right font-mono tabular-nums">{gib(user.storage_used_gib)}</Table.Cell>
									</Table.Row>
								{:else}
									<Table.Row>
										<Table.Cell colspan={8} class="h-24 text-center text-muted-foreground">No users match your filter.</Table.Cell>
									</Table.Row>
								{/each}
							</Table.Body>
						</Table.Root>
					</div>
				{/if}
</Section>
	</Page>
</OperatorOnly>
