<script lang="ts">
	import type { ComponentProps } from 'svelte';
	import SettingsIcon from 'phosphor-svelte/lib/Gear';
	import UsersIcon from 'phosphor-svelte/lib/Users';
	import SlidersIcon from 'phosphor-svelte/lib/SlidersHorizontal';
	import { page } from '$app/state';
	import * as Sidebar from '#lib/components/ui/sidebar/index.js';
	import type { WithoutChildren } from '#lib/utils.js';
	import { session } from '#lib/session.svelte.js';

	let { ...restProps }: WithoutChildren<ComponentProps<typeof Sidebar.Group>> = $props();

	const items = $derived([
		{ title: 'Account', url: '/settings/account', icon: SettingsIcon },
		// Operator pages (SPEC 19.6).
		...(session.me?.operator
			? [
					{ title: 'Users', url: '/settings/users', icon: UsersIcon },
					{ title: 'Configuration', url: '/settings/configuration', icon: SlidersIcon }
				]
			: [])
	]);
</script>

<Sidebar.Group {...restProps}>
	<Sidebar.GroupLabel>Settings</Sidebar.GroupLabel>
	<Sidebar.GroupContent>
		<Sidebar.Menu>
			{#each items as item (item.title)}
				<Sidebar.MenuItem>
					<Sidebar.MenuButton isActive={page.url.pathname === item.url}>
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
