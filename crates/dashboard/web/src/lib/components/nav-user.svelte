<script lang="ts">
	import EllipsisVerticalIcon from 'phosphor-svelte/lib/DotsThreeVertical';
	import LogOutIcon from 'phosphor-svelte/lib/SignOut';
	import UserIcon from 'phosphor-svelte/lib/UserCircle';
	import UsersIcon from 'phosphor-svelte/lib/Users';
	import SlidersIcon from 'phosphor-svelte/lib/SlidersHorizontal';
	import PaletteIcon from 'phosphor-svelte/lib/Palette';
	import * as Avatar from '#lib/components/ui/avatar/index.js';
	import * as DropdownMenu from '#lib/components/ui/dropdown-menu/index.js';
	import * as Sidebar from '#lib/components/ui/sidebar/index.js';
	import AppearanceItems from './appearance-items.svelte';
	import { signOut, type Whoami } from '#lib/api.js';

	let { me }: { me: Whoami } = $props();

	const sidebar = Sidebar.useSidebar();
	const initials = $derived(me.user.name.slice(0, 2).toUpperCase());

	// The settings pages live in this menu. Users and Configuration are the
	// operator pages (SPEC 19.6).
	const pages = $derived([
		{ title: 'Account', url: '/settings/account', icon: UserIcon },
		...(me.operator
			? [
					{ title: 'Users', url: '/settings/users', icon: UsersIcon },
					{ title: 'Configuration', url: '/settings/configuration', icon: SlidersIcon }
				]
			: [])
	]);
</script>

<Sidebar.Menu>
	<Sidebar.MenuItem>
		<DropdownMenu.Root>
			<DropdownMenu.Trigger>
				{#snippet child({ props })}
					<Sidebar.MenuButton
						{...props}
						size="lg"
						class="data-[state=open]:bg-sidebar-accent data-[state=open]:text-sidebar-accent-foreground"
					>
						<Avatar.Root class="size-8 rounded-lg">
							<Avatar.Fallback class="rounded-lg">{initials}</Avatar.Fallback>
						</Avatar.Root>
						<div class="grid flex-1 text-start text-sm leading-tight">
							<span class="truncate font-medium">{me.user.name}</span>
							<span class="truncate text-xs text-muted-foreground">{me.user.email}</span>
						</div>
						<EllipsisVerticalIcon class="ms-auto size-4" />
					</Sidebar.MenuButton>
				{/snippet}
			</DropdownMenu.Trigger>
			<DropdownMenu.Content
				class="w-(--bits-dropdown-menu-anchor-width) min-w-56 rounded-lg"
				side={sidebar.isMobile ? 'bottom' : 'right'}
				align="end"
				sideOffset={4}
			>
				<DropdownMenu.Label class="p-0 font-normal">
					<div class="flex items-center gap-2 px-1 py-1.5 text-start text-sm">
						<Avatar.Root class="size-8 rounded-lg">
							<Avatar.Fallback class="rounded-lg">{initials}</Avatar.Fallback>
						</Avatar.Root>
						<div class="grid flex-1 text-start text-sm leading-tight">
							<span class="truncate font-medium">{me.user.name}</span>
							<span class="truncate text-xs text-muted-foreground">{me.user.email}</span>
						</div>
					</div>
				</DropdownMenu.Label>
				<DropdownMenu.Separator />
				<DropdownMenu.Group>
					{#each pages as item (item.url)}
						<DropdownMenu.Item>
							{#snippet child({ props })}
								<a href={item.url} {...props}><item.icon /> {item.title}</a>
							{/snippet}
						</DropdownMenu.Item>
					{/each}
				</DropdownMenu.Group>
				<DropdownMenu.Separator />
				<DropdownMenu.Sub>
					<DropdownMenu.SubTrigger><PaletteIcon /> Appearance</DropdownMenu.SubTrigger>
					<DropdownMenu.SubContent class="min-w-44">
						<AppearanceItems />
					</DropdownMenu.SubContent>
				</DropdownMenu.Sub>
				<DropdownMenu.Separator />
				<DropdownMenu.Item onSelect={signOut}>
					<LogOutIcon />
					Sign out
				</DropdownMenu.Item>
			</DropdownMenu.Content>
		</DropdownMenu.Root>
	</Sidebar.MenuItem>
</Sidebar.Menu>
