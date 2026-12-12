<script lang="ts">
	// The images a VM can start from (SPEC 7.7). One block per image: whether
	// each architecture is ready and on which machines, the version, and the
	// viewer's VMs built on it, marked when a newer version exists.
	import DiscIcon from 'phosphor-svelte/lib/Disc';
	import CheckCircleIcon from 'phosphor-svelte/lib/CheckCircle';
	import ClockIcon from 'phosphor-svelte/lib/Clock';
	import PlusIcon from 'phosphor-svelte/lib/Plus';
	import ArrowSquareOutIcon from 'phosphor-svelte/lib/ArrowSquareOut';
	import * as Empty from '#lib/components/ui/empty/index.js';
	import * as Tooltip from '#lib/components/ui/tooltip/index.js';
	import { Badge } from '#lib/components/ui/badge/index.js';
	import { Button } from '#lib/components/ui/button/index.js';
	import type { ImageStatus, Instance } from '#lib/api.js';
	import { session } from '#lib/session.svelte.js';

	let { images }: { images: ImageStatus[] } = $props();

	type ArchRow = ImageStatus['arches'][number];
	const short = (checksum: string) => checksum.replace(/^sha256[:-]/, '').slice(0, 12);
	const versions = (arch: ArchRow) => [...new Set(arch.holders.map((h) => h.checksum))];
	const file = (url: string) => url.split('/').pop() || url;

	// The viewer's VMs on an image. One is outdated when the machines hold
	// a version for its architecture and none of them is the one it runs.
	function vmsOn(image: ImageStatus): { vm: Instance; outdated: boolean }[] {
		return session.instances
			.filter((vm) => vm.image === image.name)
			.map((vm) => {
				const current = image.arches.find((a) => a.arch === vm.arch);
				const held = current ? versions(current) : [];
				return { vm, outdated: held.length > 0 && !held.includes(vm.base_checksum) };
			});
	}
</script>

{#if images.length === 0}
	<Empty.Root class="border border-dashed">
		<Empty.Header>
			<Empty.Media variant="icon"><DiscIcon /></Empty.Media>
			<Empty.Title>No images</Empty.Title>
			<Empty.Description>
				Operators can add images under <span class="font-mono">[[images]]</span> in the config file.
			</Empty.Description>
		</Empty.Header>
	</Empty.Root>
{:else}
	<div class="flex flex-col divide-y border-y">
		{#each images as image (image.name)}
			{@const mine = vmsOn(image)}
			<article class="flex flex-col gap-4 py-5">
				<div class="flex flex-wrap items-center gap-x-3 gap-y-2">
					<h3 class="font-mono text-base font-semibold">{image.name}</h3>
					{#if image.retired}<Badge variant="outline">Retired</Badge>{/if}
					<span class="text-xs text-muted-foreground">
						{mine.length === 0 ? 'None of your VMs' : mine.length === 1 ? '1 of your VMs' : `${mine.length} of your VMs`}
					</span>
					{#if !image.retired}
						<Button variant="outline" size="sm" class="ms-auto" href="/new?image={encodeURIComponent(image.name)}">
							<PlusIcon /> New VM
						</Button>
					{/if}
				</div>

				{#if image.retired}
					<p class="text-xs text-muted-foreground">This image can no longer be used to create new VMs.</p>
				{:else}
					<div class="grid grid-cols-[auto_1fr] items-center gap-x-6 gap-y-2 text-xs @3xl/main:grid-cols-[5rem_minmax(0,1.2fr)_auto_minmax(0,1fr)]">
						{#each image.arches as arch (arch.arch)}
							{@const held = versions(arch)}
							<span class="font-mono">{arch.arch}</span>
							<span class="flex min-w-0 items-center gap-1.5">
								{#if arch.holders.length}
									<CheckCircleIcon class="size-4 shrink-0 text-green-600 dark:text-green-400" />
									<span class="truncate">
										Ready on <span class="font-mono">{arch.holders.map((h) => h.host).join(', ')}</span>
									</span>
								{:else}
									<ClockIcon class="size-4 shrink-0 text-muted-foreground" />
									<span class="text-muted-foreground">Not downloaded yet</span>
								{/if}
							</span>
							<!-- With nothing to show, this cell is only a column placeholder on
							     a wide page, and is dropped on a narrow one. -->
							<span
								class="col-start-2 items-center gap-2 @3xl/main:col-start-auto {held.length || arch.pinned
									? 'flex'
									: 'hidden @3xl/main:flex'}"
							>
								{#each held as checksum (checksum)}
									<Tooltip.Root>
										<Tooltip.Trigger class="font-mono">{short(checksum)}</Tooltip.Trigger>
										<Tooltip.Content class="font-mono">{checksum}</Tooltip.Content>
									</Tooltip.Root>
								{/each}
								{#if arch.pinned}<Badge variant="secondary">Pinned</Badge>{/if}
								<!-- The count covers every user's VMs, so only an operator sees
								     it. Everyone sees their own outdated VMs by name below. -->
								{#if session.me?.operator && arch.older_instances > 0}
									<Badge variant="outline">
										{arch.older_instances} outdated across all users
									</Badge>
								{/if}
							</span>
							<a
								href={arch.url}
								target="_blank"
								rel="noopener"
								title={arch.url}
								class="col-start-2 flex min-w-0 items-center gap-1 text-muted-foreground hover:text-foreground @3xl/main:col-start-auto @3xl/main:justify-end"
							>
								<span class="truncate font-mono">{file(arch.url)}</span>
								<ArrowSquareOutIcon class="size-3.5 shrink-0" />
							</a>
						{/each}
					</div>
				{/if}

				{#if mine.length}
					<div class="flex flex-wrap items-center gap-2 text-xs">
						<span class="text-muted-foreground">Your VMs</span>
						{#each mine as { vm, outdated } (vm.uuid)}
							<Badge variant="secondary" href="/vm/{vm.uuid}" class="font-mono">
								{vm.name}{#if outdated}<span class="font-sans font-normal text-muted-foreground">outdated</span>{/if}
							</Badge>
						{/each}
					</div>
				{/if}
			</article>
		{/each}
	</div>
{/if}
