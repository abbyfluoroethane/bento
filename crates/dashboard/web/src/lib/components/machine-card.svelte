<script lang="ts">
	// One machine (SPEC 17.4): what it uses now, and what its VMs have been
	// promised of it. It counts only the instances it holds.
	import * as Card from '#lib/components/ui/card/index.js';
	import Metric from './metric.svelte';
	import UsageChart from './usage-chart.svelte';
	import MeterRow, { meterGrid } from './meter-row.svelte';
	import SampleBadge from './sample-badge.svelte';
	import type { Machine } from '#lib/api.js';
	import { gib, gibTick, latest, mib, pct } from '#lib/format.js';

	let { machine }: { machine: Machine } = $props();

	const cpuNow = $derived(latest(machine.cpu_pct));
	const memoryNow = $derived(latest(machine.memory_used_mib));
	const p = $derived(machine.provisioned);
	const promised = $derived([
		{ label: 'vCPU', used: p.vcpu, total: machine.cpu_count, format: String },
		{ label: 'Memory', used: p.memory_mib, total: machine.memory_total_mib, format: mib },
		{ label: 'Disk', used: p.disk_gib, total: machine.storage_total_gib, format: gib }
	]);
</script>

<!-- One node: its name, then two cards, one above the other. "Used" is what the
     machine measures now; "Provisioned to VMs" is what its VMs were promised
     of it. The frames keep the two kinds of figure apart, and the gap
     between nodes keeps the nodes apart. -->
<article class="flex flex-col gap-3">
	<div class="flex flex-wrap items-center gap-x-3 gap-y-1">
		<h3 class="font-mono font-semibold">{machine.name}</h3>
		<span class="text-xs text-muted-foreground">{p.instances} {p.instances === 1 ? 'VM' : 'VMs'}</span>
		<SampleBadge show={machine.placeholder} />
	</div>
	<div class="flex flex-col gap-3">
		<Card.Root>
			<Card.Header><Card.Title>Used</Card.Title></Card.Header>
			<Card.Content class="flex flex-col gap-8">
				<div class="grid gap-x-10 gap-y-8 @3xl/main:grid-cols-2">
					<Metric label="Processor" value={cpuNow === null ? null : pct(cpuNow)} of="of {machine.cpu_count} CPUs">
						<UsageChart series={machine.cpu_pct} label="Processor" format={pct} max={100} />
					</Metric>
					<Metric
						label="Memory"
						value={memoryNow === null ? null : `${(memoryNow / 1024).toFixed(1)} GiB`}
						of="of {mib(machine.memory_total_mib)}"
					>
						<UsageChart
							series={machine.memory_used_mib}
							label="Memory"
							format={gibTick}
							max={machine.memory_total_mib / 1024}
							scale={1024}
						/>
					</Metric>
				</div>
				<div class={meterGrid}>
					<MeterRow label="Storage" used={machine.storage_used_gib} total={machine.storage_total_gib} format={gib} />
				</div>
			</Card.Content>
		</Card.Root>
		<Card.Root>
			<Card.Header><Card.Title>Provisioned to VMs</Card.Title></Card.Header>
			<!-- Full width, so the rows share the grid of the storage row above
			     and every bar starts and ends at the same place. -->
			<Card.Content class={meterGrid}>
				{#each promised as row (row.label)}
					<MeterRow label={row.label} used={row.used} total={row.total} format={row.format} />
				{/each}
			</Card.Content>
		</Card.Root>
	</div>
</article>
