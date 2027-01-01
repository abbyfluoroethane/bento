<script lang="ts">
	// The primary view: one row per VM, sorted by name. Built from
	// the dashboard block's data table: view tabs with counts, a column
	// picker, and paging.
	import ColumnsIcon from 'phosphor-svelte/lib/Columns';
	import ChevronDownIcon from 'phosphor-svelte/lib/CaretDown';
	import ChevronLeftIcon from 'phosphor-svelte/lib/CaretLeft';
	import ChevronRightIcon from 'phosphor-svelte/lib/CaretRight';
	import ChevronsLeftIcon from 'phosphor-svelte/lib/CaretDoubleLeft';
	import ChevronsRightIcon from 'phosphor-svelte/lib/CaretDoubleRight';
	import PlusIcon from 'phosphor-svelte/lib/Plus';
	import SearchIcon from 'phosphor-svelte/lib/MagnifyingGlass';
	import ServerIcon from 'phosphor-svelte/lib/HardDrives';
	import GlobeIcon from 'phosphor-svelte/lib/Globe';
	import LockIcon from 'phosphor-svelte/lib/Lock';
	import EyeOffIcon from 'phosphor-svelte/lib/EyeSlash';
	import * as DropdownMenu from '#lib/components/ui/dropdown-menu/index.js';
	import * as Select from '#lib/components/ui/select/index.js';
	import * as Table from '#lib/components/ui/table/index.js';
	import * as Tabs from '#lib/components/ui/tabs/index.js';
	import * as Empty from '#lib/components/ui/empty/index.js';
	import * as InputGroup from '#lib/components/ui/input-group/index.js';
	import { Badge } from '#lib/components/ui/badge/index.js';
	import { Button } from '#lib/components/ui/button/index.js';
	import { Label } from '#lib/components/ui/label/index.js';
	import { Skeleton } from '#lib/components/ui/skeleton/index.js';
	import StateBadge from './state-badge.svelte';
	import InstanceMenu from './instance-menu.svelte';
	import type { Instance } from '#lib/api.js';
	import { ago, date } from '#lib/format.js';
	import { session } from '#lib/session.svelte.js';

	let { instances, loading }: { instances: Instance[]; loading: boolean } = $props();

	const views = $derived([
		{ id: 'all', label: 'All', rows: instances },
		{ id: 'running', label: 'Running', rows: instances.filter((vm) => vm.state === 'running') },
		{ id: 'stopped', label: 'Stopped', rows: instances.filter((vm) => vm.state === 'stopped') },
		{ id: 'shared', label: 'Shared with you', rows: instances.filter((vm) => vm.shared_with_me) }
	]);
	let view = $state('all');
	let search = $state('');

	const rows = $derived.by(() => {
		const q = search.trim().toLowerCase();
		return (views.find((v) => v.id === view)?.rows ?? instances)
			.filter(
				(vm) =>
					!q ||
					vm.name.includes(q) ||
					vm.address.includes(q) ||
					vm.image.toLowerCase().includes(q) ||
					vm.owner.toLowerCase().includes(q)
			)
			.toSorted((a, b) => a.name.localeCompare(b.name));
	});

	// `name` and `actions` cannot be hidden.
	const columns = [
		{ id: 'name', header: 'Name' },
		{ id: 'state', header: 'State' },
		{ id: 'address', header: 'Address' },
		{ id: 'image', header: 'Image' },
		{ id: 'arch', header: 'Arch' },
		{ id: 'visibility', header: 'Visibility' },
		{ id: 'last used', header: 'Last used' },
		{ id: 'actions', header: '' }
	] as const;
	const hideable = columns.slice(1, -1);
	let hidden = $state<Partial<Record<(typeof columns)[number]['id'], boolean>>>({});
	const shown = $derived(columns.filter((column) => !hidden[column.id]));

	let pageSize = $state(10);
	// A new view or filter starts again at the first page.
	let pageIndex = $derived.by(() => {
		void view;
		void search;
		return 0;
	});
	const pageCount = $derived(Math.ceil(rows.length / pageSize));
	// Rows can disappear under a page, so keep the page in range.
	const page = $derived(Math.max(0, Math.min(pageIndex, pageCount - 1)));
	const pageRows = $derived(rows.slice(page * pageSize, (page + 1) * pageSize));

	function setPageSize(size: number) {
		// Keep the first row on the page in view.
		pageIndex = Math.floor((page * pageSize) / size);
		pageSize = size;
	}
</script>

<Tabs.Root bind:value={view} class="w-full flex-col justify-start gap-4">
	<div class="flex flex-wrap items-center justify-between gap-2">
		<Label for="view-selector" class="sr-only">View</Label>
		<Select.Root type="single" bind:value={view}>
			<Select.Trigger class="flex w-fit @4xl/main:hidden" size="sm" id="view-selector">
				{views.find((v) => v.id === view)?.label}
			</Select.Trigger>
			<Select.Content>
				{#each views as v (v.id)}
					<Select.Item value={v.id}>{v.label}</Select.Item>
				{/each}
			</Select.Content>
		</Select.Root>
		<Tabs.List
			class="hidden @4xl/main:flex"
		>
			{#each views as v (v.id)}
				<Tabs.Trigger value={v.id}>
					{v.label}
				</Tabs.Trigger>
			{/each}
		</Tabs.List>
		<div class="flex items-center gap-2">
			<InputGroup.Root class="h-8 w-44 lg:w-56">
				<InputGroup.Input placeholder="Filter VMs…" bind:value={search} aria-label="Filter VMs" />
				<InputGroup.Addon><SearchIcon /></InputGroup.Addon>
			</InputGroup.Root>
			<DropdownMenu.Root>
				<DropdownMenu.Trigger>
					{#snippet child({ props })}
						<Button variant="outline" size="sm" {...props}>
							<ColumnsIcon />
							<span class="hidden lg:inline">Columns</span>
							<ChevronDownIcon />
						</Button>
					{/snippet}
				</DropdownMenu.Trigger>
				<DropdownMenu.Content align="end" class="w-48">
					{#each hideable as column (column.id)}
						<DropdownMenu.CheckboxItem
							class="capitalize"
							checked={!hidden[column.id]}
							onCheckedChange={(value) => (hidden[column.id] = !value)}
						>
							{column.id}
						</DropdownMenu.CheckboxItem>
					{/each}
				</DropdownMenu.Content>
			</DropdownMenu.Root>
			<Button size="sm" href="/new">
				<PlusIcon />
				<span class="hidden lg:inline">New VM</span>
			</Button>
		</div>
	</div>
	<div class="relative flex flex-col gap-4 overflow-auto">
		{#if loading}
			<div class="flex flex-col gap-2 rounded-lg border p-4">
				{#each [0, 1, 2] as i (i)}<Skeleton class="h-8 w-full" />{/each}
			</div>
		{:else if instances.length === 0}
			<Empty.Root class="border border-dashed">
				<Empty.Header>
					<Empty.Media variant="icon"><ServerIcon /></Empty.Media>
					<Empty.Title>No VMs yet</Empty.Title>
					<Empty.Description>
						You don't have any VMs yet. Create one to get started.
					</Empty.Description>
				</Empty.Header>
				<Empty.Content><Button href="/new"><PlusIcon /> New VM</Button></Empty.Content>
			</Empty.Root>
		{:else}
			<div class="overflow-hidden rounded-lg border">
				<Table.Root>
					<Table.Header class="sticky top-0 z-10 bg-muted">
						<Table.Row>
							{#each shown as column (column.id)}
								<Table.Head>{column.header}</Table.Head>
							{/each}
						</Table.Row>
					</Table.Header>
					<Table.Body>
						{#each pageRows as vm (vm.uuid)}
							<Table.Row>
								{#each shown as column (column.id)}
									<Table.Cell>{@render cell(column.id, vm)}</Table.Cell>
								{/each}
							</Table.Row>
						{:else}
							<Table.Row>
								<Table.Cell colspan={columns.length} class="h-24 text-center text-muted-foreground">
									No VMs match your filter.
								</Table.Cell>
							</Table.Row>
						{/each}
					</Table.Body>
				</Table.Root>
			</div>
			<div class="flex items-center justify-between">
				<div class="hidden flex-1 text-sm text-muted-foreground lg:flex">
					{rows.length} of {instances.length} VMs
				</div>
				<div class="flex w-full items-center gap-8 lg:w-fit">
					<div class="hidden items-center gap-2 lg:flex">
						<Label for="rows-per-page" class="text-sm font-medium">Rows per page</Label>
						<Select.Root
							type="single"
							bind:value={() => `${pageSize}`, (v) => setPageSize(Number(v))}
						>
							<Select.Trigger size="sm" class="w-20" id="rows-per-page">
								{pageSize}
							</Select.Trigger>
							<Select.Content side="top">
								{#each [10, 20, 30, 40, 50] as size (size)}
									<Select.Item value={size.toString()}>{size}</Select.Item>
								{/each}
							</Select.Content>
						</Select.Root>
					</div>
					<div class="flex w-fit items-center justify-center text-sm font-medium">
						Page {page + 1} of {Math.max(pageCount, 1)}
					</div>
					<div class="ms-auto flex items-center gap-2 lg:ms-0">
						<Button
							variant="outline"
							class="hidden h-8 w-8 p-0 lg:flex"
							onclick={() => (pageIndex = 0)}
							disabled={page === 0}
						>
							<span class="sr-only">Go to first page</span>
							<ChevronsLeftIcon />
						</Button>
						<Button
							variant="outline"
							class="size-8"
							size="icon"
							onclick={() => (pageIndex = page - 1)}
							disabled={page === 0}
						>
							<span class="sr-only">Go to previous page</span>
							<ChevronLeftIcon />
						</Button>
						<Button
							variant="outline"
							class="size-8"
							size="icon"
							onclick={() => (pageIndex = page + 1)}
							disabled={page >= pageCount - 1}
						>
							<span class="sr-only">Go to next page</span>
							<ChevronRightIcon />
						</Button>
						<Button
							variant="outline"
							class="hidden size-8 lg:flex"
							size="icon"
							onclick={() => (pageIndex = pageCount - 1)}
							disabled={page >= pageCount - 1}
						>
							<span class="sr-only">Go to last page</span>
							<ChevronsRightIcon />
						</Button>
					</div>
				</div>
			</div>
		{/if}
	</div>
</Tabs.Root>

{#snippet cell(column: (typeof columns)[number]['id'], vm: Instance)}
	{#if column === 'name'}
		<div class="flex flex-col">
			<a href="/vm/{vm.uuid}" class="font-mono font-medium hover:underline">{vm.name}</a>
			{#if vm.shared_with_me}
				<span class="text-xs text-muted-foreground">shared by {vm.owner}</span>
			{/if}
		</div>
	{:else if column === 'state'}
		<StateBadge state={vm.state} />
	{:else if column === 'address' || column === 'image' || column === 'arch'}
		<span class="font-mono text-sm">{vm[column]}</span>
	{:else if column === 'visibility'}
		<Badge variant="outline" class="px-1.5 text-muted-foreground">
			{#if vm.visibility === 'public'}<GlobeIcon />{:else if vm.visibility === 'private'}<LockIcon />{:else}<EyeOffIcon />{/if}
			{vm.visibility}
		</Badge>
	{:else if column === 'last used'}
		<span class="text-sm text-muted-foreground" title={date(vm.last_seen_at)}>{ago(vm.last_seen_at, session.polledAt)}</span>
	{:else}
		<InstanceMenu {vm} />
	{/if}
{/snippet}
