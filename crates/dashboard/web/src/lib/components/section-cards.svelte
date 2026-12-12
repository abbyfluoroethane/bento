<script lang="ts">
	// What the viewer has provisioned, one figure to a card. With one
	// machine each figure stands against that machine; with more, a total
	// would name a machine that does not exist, so the figure stands alone
	// (SPEC 8.1, 17.4).
	import * as Card from '#lib/components/ui/card/index.js';
	import { Skeleton } from '#lib/components/ui/skeleton/index.js';
	import type { Machine, Usage } from '#lib/api.js';
	import { gib, mib } from '#lib/format.js';

	let {
		usage,
		machines,
		running
	}: { usage: Usage | null; machines: Machine[] | null; running: number } = $props();

	const only = $derived(machines?.length === 1 ? machines[0] : null);
	const figures = $derived(
		usage
			? [
					{ label: 'VMs', value: String(usage.instances), note: `${running} running` },
					{ label: 'vCPU', value: String(usage.vcpu), note: only ? `of ${only.cpu_count}` : 'provisioned' },
					{
						label: 'Memory',
						value: mib(usage.memory_mib),
						note: only ? `of ${mib(only.memory_total_mib)}` : 'provisioned'
					},
					{
						label: 'Disk',
						value: gib(usage.disk_gib),
						note: only ? `of ${gib(only.storage_total_gib)}` : 'provisioned'
					}
				]
			: null
	);
</script>

<!-- Four cards across the full width; two by two when the page is narrow. -->
<dl class="grid grid-cols-2 gap-3 @3xl/main:grid-cols-4">
	{#if figures}
		{#each figures as figure (figure.label)}
			<Card.Root>
				<Card.Content class="flex flex-col">
					<dt class="text-sm text-muted-foreground">{figure.label}</dt>
					<dd class="flex flex-wrap items-baseline gap-x-2">
						<span class="text-2xl font-semibold">{figure.value}</span>
						<span class="text-xs text-muted-foreground">{figure.note}</span>
					</dd>
				</Card.Content>
			</Card.Root>
		{/each}
	{:else}
		{#each [0, 1, 2, 3] as i (i)}<Skeleton class="h-24 w-full" />{/each}
	{/if}
</dl>
