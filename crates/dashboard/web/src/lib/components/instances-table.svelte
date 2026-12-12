<script lang="ts">
	// The primary view (SPEC 17.4): one row per VM, sorted by name. Built from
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
	import {
		FlexRender,
		createColumnHelper,
		createTable,
		renderComponent
	} from '@tanstack/svelte-table';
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
	import NameCell from './cells/name-cell.svelte';
	import MonoCell from './cells/mono-cell.svelte';
	import TextCell from './cells/text-cell.svelte';
	import VisibilityCell from './cells/visibility-cell.svelte';
	import { features, type InstanceTableFeatures } from './data-table-features.js';
	import type { Instance } from '#lib/api.js';
	import { ago, date } from '#lib/format.js';

	let { instances, loading }: { instances: Instance[]; loading: boolean } = $props();

	const views = $derived([
		{ id: 'all', label: 'All', rows: instances },
		{ id: 'running', label: 'Running', rows: instances.filter((vm) => vm.state === 'running') },
		{ id: 'stopped', label: 'Stopped', rows: instances.filter((vm) => vm.state === 'stopped') },
		{ id: 'shared', label: 'Shared with you', rows: instances.filter((vm) => vm.shared_with_me) }
	]);
	let view = $state('all');
	let search = $state('');

	const rows = $derived(
		(views.find((v) => v.id === view)?.rows ?? instances)
			.filter((vm) => {
				const q = search.trim().toLowerCase();
				return (
					!q ||
					vm.name.includes(q) ||
					vm.address.includes(q) ||
					vm.image.toLowerCase().includes(q) ||
					vm.owner.toLowerCase().includes(q)
				);
			})
			.toSorted((a, b) => a.name.localeCompare(b.name))
	);

	const columnHelper = createColumnHelper<InstanceTableFeatures, Instance>();
	const columns = columnHelper.columns([
		columnHelper.accessor('name', {
			header: 'Name',
			cell: ({ row }) => renderComponent(NameCell, { vm: row.original }),
			enableHiding: false
		}),
		columnHelper.accessor('state', {
			header: 'State',
			cell: ({ row }) => renderComponent(StateBadge, { state: row.original.state })
		}),
		columnHelper.accessor('address', {
			header: 'Address',
			cell: ({ row }) => renderComponent(MonoCell, { value: row.original.address })
		}),
		columnHelper.accessor('image', {
			header: 'Image',
			cell: ({ row }) => renderComponent(MonoCell, { value: row.original.image })
		}),
		columnHelper.accessor('arch', {
			header: 'Arch',
			cell: ({ row }) => renderComponent(MonoCell, { value: row.original.arch })
		}),
		columnHelper.accessor('visibility', {
			header: 'Visibility',
			cell: ({ row }) => renderComponent(VisibilityCell, { visibility: row.original.visibility })
		}),
		columnHelper.accessor('last_seen_at', {
			id: 'last used',
			header: 'Last used',
			cell: ({ row }) =>
				renderComponent(TextCell, {
					value: ago(row.original.last_seen_at),
					title: date(row.original.last_seen_at)
				})
		}),
		columnHelper.display({
			id: 'actions',
			cell: ({ row }) => renderComponent(InstanceMenu, { vm: row.original })
		})
	]);

	const table = createTable({
		features,
		get data() {
			return rows;
		},
		columns,
		getRowId: (row) => row.uuid
	});

	const pagination = $derived(table.atoms.pagination.get());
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
			class="hidden **:data-[slot=badge]:size-5 **:data-[slot=badge]:rounded-full **:data-[slot=badge]:bg-muted-foreground/30 **:data-[slot=badge]:px-1 @4xl/main:flex"
		>
			{#each views as v (v.id)}
				<Tabs.Trigger value={v.id}>
					{v.label}
					{#if v.rows.length > 0}
						<Badge variant="secondary">{v.rows.length}</Badge>
					{/if}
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
					{#each table
						.getAllColumns()
						.filter((col) => typeof col.accessorFn !== 'undefined' && col.getCanHide()) as column (column.id)}
						<DropdownMenu.CheckboxItem
							class="capitalize"
							checked={column.getIsVisible()}
							onCheckedChange={(value) => column.toggleVisibility(!!value)}
						>
							{column.id.replace('_', ' ')}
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
						{#each table.getHeaderGroups() as headerGroup (headerGroup.id)}
							<Table.Row>
								{#each headerGroup.headers as header (header.id)}
									<Table.Head colspan={header.colSpan}>
										{#if !header.isPlaceholder}<FlexRender {header} />{/if}
									</Table.Head>
								{/each}
							</Table.Row>
						{/each}
					</Table.Header>
					<Table.Body>
						{#if table.getRowModel().rows?.length}
							{#each table.getRowModel().rows as row (row.id)}
								<Table.Row>
									{#each row.getVisibleCells() as cell (cell.id)}
										<Table.Cell><FlexRender {cell} /></Table.Cell>
									{/each}
								</Table.Row>
							{/each}
						{:else}
							<Table.Row>
								<Table.Cell colspan={columns.length} class="h-24 text-center text-muted-foreground">
									No VMs match your filter.
								</Table.Cell>
							</Table.Row>
						{/if}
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
							bind:value={() => `${pagination.pageSize}`, (v) => table.setPageSize(Number(v))}
						>
							<Select.Trigger size="sm" class="w-20" id="rows-per-page">
								{pagination.pageSize}
							</Select.Trigger>
							<Select.Content side="top">
								{#each [10, 20, 30, 40, 50] as pageSize (pageSize)}
									<Select.Item value={pageSize.toString()}>{pageSize}</Select.Item>
								{/each}
							</Select.Content>
						</Select.Root>
					</div>
					<div class="flex w-fit items-center justify-center text-sm font-medium">
						Page {pagination.pageIndex + 1} of {Math.max(table.getPageCount(), 1)}
					</div>
					<div class="ms-auto flex items-center gap-2 lg:ms-0">
						<Button
							variant="outline"
							class="hidden h-8 w-8 p-0 lg:flex"
							onclick={() => table.setPageIndex(0)}
							disabled={!table.getCanPreviousPage()}
						>
							<span class="sr-only">Go to first page</span>
							<ChevronsLeftIcon />
						</Button>
						<Button
							variant="outline"
							class="size-8"
							size="icon"
							onclick={() => table.previousPage()}
							disabled={!table.getCanPreviousPage()}
						>
							<span class="sr-only">Go to previous page</span>
							<ChevronLeftIcon />
						</Button>
						<Button
							variant="outline"
							class="size-8"
							size="icon"
							onclick={() => table.nextPage()}
							disabled={!table.getCanNextPage()}
						>
							<span class="sr-only">Go to next page</span>
							<ChevronRightIcon />
						</Button>
						<Button
							variant="outline"
							class="hidden size-8 lg:flex"
							size="icon"
							onclick={() => table.setPageIndex(table.getPageCount() - 1)}
							disabled={!table.getCanNextPage()}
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
