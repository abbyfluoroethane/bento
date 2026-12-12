<script lang="ts">
	// A VM at a glance: what it uses now, then what it is. Readings lead as
	// figures; each chart sits under its own figure. Facts are grouped by
	// the question they answer: how to reach it, what it has, where it
	// came from.
	import { Skeleton } from '#lib/components/ui/skeleton/index.js';
	import Section from '#lib/components/section.svelte';
	import Metric from '#lib/components/metric.svelte';
	import UsageChart from '#lib/components/usage-chart.svelte';
	import MeterRow, { meterGrid } from '#lib/components/meter-row.svelte';
	import Facts, { type Fact } from '#lib/components/facts.svelte';
	import WindowSelect from '#lib/components/window-select.svelte';
	import SampleBadge from '#lib/components/sample-badge.svelte';
	import ErrorAlert from '#lib/components/error-alert.svelte';
	import { api } from '#lib/api.js';
	import { Poll } from '#lib/poll.svelte.js';
	import { useVm } from '#lib/vm.svelte.js';
	import { session } from '#lib/session.svelte.js';
	import { ago, date, gib, gibTick, latest, mib, pct } from '#lib/format.js';

	const vmPage = useVm();
	const vm = $derived(vmPage.vm!);

	let windowSeconds = $state(3600);
	const metrics = new Poll(() => api.metrics(vmPage.uuid, windowSeconds));
	$effect(metrics.start);
	$effect(() => {
		void windowSeconds;
		void metrics.refresh();
	});

	// A VM that is not running has no reading now, whatever the chart still
	// holds from before.
	const up = $derived(vm.state === 'running');
	const m = $derived(metrics.value);
	const cpuNow = $derived(up && m ? latest(m.cpu_pct) : null);
	const memoryNow = $derived(up && m ? latest(m.memory_used_mib) : null);
	const memoryGib = $derived(vm.memory_mib / 1024);
	// The reading in the unit of its ceiling, so "0.6 GiB of 2 GiB" compares
	// at a glance where "646 MiB of 2 GiB" does not.
	const sameUnit = (used: number) => (memoryGib >= 1 ? `${(used / 1024).toFixed(1)} GiB` : mib(used));

	const access = $derived<Fact[]>([
		{ label: 'SSH', value: session.ssh(vm.name), mono: true, copy: true },
		vm.visibility === 'off'
			? { label: 'Website', value: 'Off' }
			: { label: 'Website', value: session.url(vm.name), mono: true, href: session.url(vm.name), copy: true },
		{ label: 'Visibility', value: vm.visibility[0].toUpperCase() + vm.visibility.slice(1) },
		{ label: 'HTTP port', value: String(vm.http_port), mono: true },
		{ label: 'Address', value: vm.address, mono: true, copy: true },
		{ label: 'MAC', value: vm.mac, mono: true }
	]);
	const hardware = $derived<Fact[]>([
		{ label: 'vCPU', value: String(vm.vcpu) },
		{ label: 'Memory', value: mib(vm.memory_mib) },
		{ label: 'Disk', value: gib(vm.disk_gib) },
		{ label: 'Architecture', value: vm.arch, mono: true },
		{ label: 'Nested virtualization', value: vm.nested ? 'On' : 'Off' },
		{ label: 'Memory sharing (KSM)', value: vm.ksm ? 'On' : 'Off' }
	]);
	const about = $derived<Fact[]>([
		{ label: 'Image', value: vm.image, mono: true },
		{ label: 'Image version', value: vm.base_checksum, mono: true, copy: true },
		{ label: 'Owner', value: vm.owner, mono: true },
		{ label: 'Created', value: date(vm.created_at) },
		{ label: 'Last used', value: ago(vm.last_seen_at) },
		{ label: 'UUID', value: vm.uuid, mono: true, copy: true }
	]);
</script>

<Section title="Usage" class="@container/card">
	{#snippet actions()}
		<SampleBadge show={m?.placeholder ?? false} />
		<WindowSelect bind:value={windowSeconds} />
	{/snippet}
	{#if metrics.error}
		<ErrorAlert title="Failed to load usage data" message={metrics.error} retry={() => metrics.refresh()} />
	{:else if !m}
		<Skeleton class="h-[200px] w-full" />
	{:else}
		<div class="flex flex-col gap-8">
			<div class="grid gap-x-10 gap-y-8 @3xl/main:grid-cols-2">
				<Metric label="Processor" value={cpuNow === null ? null : pct(cpuNow)} of="of {vm.vcpu} vCPU">
					<UsageChart series={m.cpu_pct} label="Processor" format={pct} max={100} />
				</Metric>
				<Metric label="Memory" value={memoryNow === null ? null : sameUnit(memoryNow)} of="of {mib(vm.memory_mib)}">
					{#if memoryGib >= 1}
						<UsageChart series={m.memory_used_mib} label="Memory" format={gibTick} max={memoryGib} scale={1024} />
					{:else}
						<UsageChart series={m.memory_used_mib} label="Memory" format={mib} max={vm.memory_mib} />
					{/if}
				</Metric>
			</div>
			<div class={meterGrid}>
				<MeterRow label="Disk" used={m.storage_used_gib} total={vm.disk_gib} format={gib} />
			</div>
		</div>
	{/if}
</Section>

<section class="grid gap-x-10 gap-y-8 py-6 @3xl/main:grid-cols-2 @5xl/main:grid-cols-3">
	<Facts title="Access" facts={access} />
	<Facts title="Hardware" facts={hardware} />
	<Facts title="About" facts={about} />
</section>
