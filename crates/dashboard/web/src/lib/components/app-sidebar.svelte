<script lang="ts">
	import type { ComponentProps } from 'svelte';
	import * as Sidebar from '#lib/components/ui/sidebar/index.js';
	import NavMain from './nav-main.svelte';
	import NavVms from './nav-vms.svelte';
	import NavSecondary from './nav-secondary.svelte';
	import NavUser from './nav-user.svelte';
	import { session } from '#lib/session.svelte.js';

	let { ...restProps }: ComponentProps<typeof Sidebar.Root> = $props();
</script>

<Sidebar.Root collapsible="offcanvas" {...restProps}>
	<Sidebar.Header>
		<Sidebar.Menu>
			<Sidebar.MenuItem>
				<Sidebar.MenuButton class="h-10 data-[slot=sidebar-menu-button]:p-1.5!">
					{#snippet child({ props })}
						<a href="/" {...props} aria-label="bento, home">
							<!-- The wordmark is a black image; as a mask it takes the text
							     color, so it follows every theme. -->
							<span
								class="block h-5 bg-current"
								style="aspect-ratio: 722 / 136; mask: url('/assets/branding/wordmark.png') no-repeat center / contain; -webkit-mask: url('/assets/branding/wordmark.png') no-repeat center / contain;"
							></span>
						</a>
					{/snippet}
				</Sidebar.MenuButton>
			</Sidebar.MenuItem>
		</Sidebar.Menu>
	</Sidebar.Header>
	<Sidebar.Content>
		<NavMain />
		<NavVms title="Your VMs" instances={session.owned} />
		{#if session.shared.length}
			<NavVms title="Shared with you" instances={session.shared} />
		{/if}
		<NavSecondary class="mt-auto" />
	</Sidebar.Content>
	<Sidebar.Footer>
		{#if session.me}
			<NavUser me={session.me} />
		{/if}
	</Sidebar.Footer>
</Sidebar.Root>
