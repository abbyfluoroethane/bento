<script lang="ts">
	import CirclePlusIcon from 'phosphor-svelte/lib/PlusCircle';
	import ServerIcon from 'phosphor-svelte/lib/HardDrives';
	import DiscIcon from 'phosphor-svelte/lib/Disc';
	import { page } from '$app/state';
	import * as Sidebar from '#lib/components/ui/sidebar/index.js';

	const items = [
		{ title: 'Overview', url: '/', icon: ServerIcon },
		{ title: 'Images', url: '/images', icon: DiscIcon }
	];
</script>

<Sidebar.Group>
	<Sidebar.GroupContent class="flex flex-col gap-2">
		<Sidebar.Menu>
			<Sidebar.MenuItem>
				<Sidebar.MenuButton
					class="min-w-8 bg-primary text-primary-foreground duration-200 ease-linear hover:bg-primary/90 hover:text-primary-foreground active:bg-primary/90 active:text-primary-foreground"
					tooltipContent="New VM"
				>
					{#snippet child({ props })}
						<a href="/new" {...props}>
							<CirclePlusIcon />
							<span>New VM</span>
						</a>
					{/snippet}
				</Sidebar.MenuButton>
			</Sidebar.MenuItem>
		</Sidebar.Menu>
		<Sidebar.Menu>
			{#each items as item (item.title)}
				<Sidebar.MenuItem>
					<Sidebar.MenuButton tooltipContent={item.title} isActive={page.url.pathname === item.url}>
						{#snippet child({ props })}
							<a href={item.url} {...props}>
								<item.icon />
								<span>{item.title}</span>
							</a>
						{/snippet}
					</Sidebar.MenuButton>
				</Sidebar.MenuItem>
			{/each}
		</Sidebar.Menu>
	</Sidebar.GroupContent>
</Sidebar.Group>
