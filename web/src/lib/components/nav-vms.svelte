<script lang="ts">
	import { page } from '$app/state';
	import * as Sidebar from '#lib/components/ui/sidebar/index.js';
	import StateDot from './state-dot.svelte';
	import type { Instance } from '#lib/api.js';
	import { session } from '#lib/session.svelte.js';

	let { title, instances }: { title: string; instances: Instance[] } = $props();
</script>

<Sidebar.Group class="group-data-[collapsible=icon]:hidden">
	<Sidebar.GroupLabel>{title}</Sidebar.GroupLabel>
	<Sidebar.Menu>
		{#if !session.loaded}
			{#each [0, 1, 2] as i (i)}
				<Sidebar.MenuItem><Sidebar.MenuSkeleton showIcon /></Sidebar.MenuItem>
			{/each}
		{:else if instances.length === 0}
			<p class="px-2 text-xs text-muted-foreground">No VMs yet.</p>
		{:else}
			{#each instances as vm (vm.uuid)}
				<Sidebar.MenuItem>
					<Sidebar.MenuButton isActive={page.url.pathname.startsWith(`/vm/${vm.uuid}`)}>
						{#snippet child({ props })}
							<a href="/vm/{vm.uuid}" {...props}>
								<StateDot state={vm.state} />
								<span class="font-mono">{vm.name}</span>
							</a>
						{/snippet}
					</Sidebar.MenuButton>
					<Sidebar.MenuBadge class="text-muted-foreground">{vm.state}</Sidebar.MenuBadge>
				</Sidebar.MenuItem>
			{/each}
		{/if}
	</Sidebar.Menu>
</Sidebar.Group>
