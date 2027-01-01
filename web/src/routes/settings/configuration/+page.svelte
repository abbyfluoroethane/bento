<script lang="ts">
	// The deployment as `serve` read it: every configuration key
	// with secrets hidden, the image status, and the database copy.
	// The file is the source of truth; an operator edits it and restarts.
	import DownloadIcon from 'phosphor-svelte/lib/DownloadSimple';
	import SearchIcon from 'phosphor-svelte/lib/MagnifyingGlass';
	import Page from '#lib/components/page.svelte';
	import Section from '#lib/components/section.svelte';
	import * as Table from '#lib/components/ui/table/index.js';
	import * as InputGroup from '#lib/components/ui/input-group/index.js';
	import { Badge } from '#lib/components/ui/badge/index.js';
	import { Button } from '#lib/components/ui/button/index.js';
	import { Skeleton } from '#lib/components/ui/skeleton/index.js';
	import OperatorOnly from '#lib/components/operator-only.svelte';
	import ImagesTable from '#lib/components/images-table.svelte';
	import ErrorAlert from '#lib/components/error-alert.svelte';
	import CopyField from '#lib/components/copy-field.svelte';
	import { api, message, type Config, type ImageStatus } from '#lib/api.js';
	import { mib } from '#lib/format.js';
	import { setCrumbs } from '#lib/crumbs.svelte.js';
	import { session } from '#lib/session.svelte.js';

	setCrumbs({ label: 'Settings', href: '/settings' }, { label: 'Configuration' });

	let config = $state<Config | null>(null);
	let images = $state<ImageStatus[] | null>(null);
	let error = $state<string | null>(null);
	let search = $state('');

	async function load() {
		try {
			[config, images] = await Promise.all([api.config(), api.images()]);
			error = null;
		} catch (e) {
			error = message(e);
		}
	}
	const isOperator = $derived(Boolean(session.me?.operator));
	$effect(() => {
		if (isOperator) void load();
	});

	const sections = $derived.by(() => {
		const q = search.trim().toLowerCase();
		const groups = new Map<string, { key: string; value: string }[]>();
		for (const s of config?.settings ?? []) {
			const full = s.section ? `${s.section}.${s.key}` : s.key;
			if (q && !full.toLowerCase().includes(q) && !s.value.toLowerCase().includes(q)) continue;
			const list = groups.get(s.section) ?? [];
			list.push({ key: s.key, value: s.value });
			groups.set(s.section, list);
		}
		return [...groups];
	});
</script>

<OperatorOnly>
	<Page>
		{#if error}
			<div class="pb-6"><ErrorAlert title="Failed to load configuration" message={error} retry={load} /></div>
		{/if}
		<Section title="Deployment" side>
{#if config}
					<dl class="grid gap-3 text-sm sm:grid-cols-2">
						<div><dt class="text-muted-foreground">Dashboard and ssh</dt><dd class="font-mono">{config.base_domain}</dd></div>
						<div><dt class="text-muted-foreground">VM websites</dt><dd class="font-mono">*.{config.instance_domain}</dd></div>
						<div>
							<dt class="text-muted-foreground">New VM defaults</dt>
							<dd>{config.defaults.vcpu} vCPU · {mib(config.defaults.memory_mib)} · {config.defaults.disk_gib} GiB</dd>
						</div>
						<div>
							<dt class="text-muted-foreground">Operators</dt>
							<dd class="flex flex-wrap gap-1">
								{#each config.operators as name (name)}<Badge variant="secondary" class="font-mono">{name}</Badge>{/each}
							</dd>
						</div>
						<div class="sm:col-span-2">
							<dt class="text-muted-foreground">Reserved names</dt>
							<dd class="flex flex-wrap gap-1">
								{#each config.reserved_names as name (name)}<Badge variant="outline" class="font-mono">{name}</Badge>{/each}
							</dd>
						</div>
					</dl>
				{:else}
					<Skeleton class="h-24 w-full" />
				{/if}
</Section>

		<Section title="Database" side>
<div class="flex  flex-col gap-4">
{#if config}<CopyField label="database path" value={config.db_path} />{/if}
<div class="flex justify-end gap-2"><Button href="/api/db.sqlite" download><DownloadIcon /> Download a copy</Button></div>
</div>
</Section>

		<Section title="Images" side>
{#if images}<ImagesTable {images} />{:else}<Skeleton class="h-24 w-full" />{/if}
</Section>

		<Section title="Configuration file" side>
	{#snippet actions()}<InputGroup.Root class="h-8 w-48">
						<InputGroup.Input placeholder="Filter keys…" bind:value={search} aria-label="Filter keys" />
						<InputGroup.Addon><SearchIcon /></InputGroup.Addon>
					</InputGroup.Root>{/snippet}
{#if !config}
					<Skeleton class="h-48 w-full" />
				{:else}
					<div class="overflow-hidden rounded-lg border">
						<Table.Root>
							<Table.Body>
								{#each sections as [section, entries] (section)}
									<Table.Row class="bg-muted hover:bg-muted">
										<Table.Cell colspan={2} class="font-mono text-xs font-semibold">
											{section ? `[${section}]` : 'Top level'}
										</Table.Cell>
									</Table.Row>
									{#each entries as entry (entry.key)}
										<Table.Row>
											<Table.Cell class="w-1/3 font-mono text-sm">{entry.key}</Table.Cell>
											<Table.Cell class="font-mono text-sm break-all whitespace-normal">
												{#if entry.value}{entry.value}{:else}<span class="text-muted-foreground">Not set</span>{/if}
											</Table.Cell>
										</Table.Row>
									{/each}
								{:else}
									<Table.Row><Table.Cell class="h-16 text-center text-muted-foreground">No keys match your filter.</Table.Cell></Table.Row>
								{/each}
							</Table.Body>
						</Table.Root>
					</div>
				{/if}
</Section>
	</Page>
</OperatorOnly>
