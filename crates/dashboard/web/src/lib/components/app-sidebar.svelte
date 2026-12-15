<script lang="ts">
	import type { ComponentProps } from 'svelte';
	import * as Sidebar from '#lib/components/ui/sidebar/index.js';
	import NavMain from './nav-main.svelte';
	import NavVms from './nav-vms.svelte';
	import NavUser from './nav-user.svelte';
	import { session } from '#lib/session.svelte.js';

	let { ...restProps }: ComponentProps<typeof Sidebar.Root> = $props();
</script>

<Sidebar.Root collapsible="offcanvas" {...restProps}>
	<Sidebar.Header>
		<!-- The wordmark is a black image; as a mask it takes the text color,
		     so it follows every theme. It is a mark, not a control. -->
		<span
			class="m-1.5 block h-5 bg-current"
			role="img"
			aria-label="bento"
			style="aspect-ratio: 722 / 136; mask: url('/assets/branding/wordmark.png') no-repeat left / contain; -webkit-mask: url('/assets/branding/wordmark.png') no-repeat left / contain;"
		></span>
	</Sidebar.Header>
	<Sidebar.Content>
		<NavMain />
		<NavVms title="Your VMs" instances={session.owned} />
		{#if session.shared.length}
			<NavVms title="Shared with you" instances={session.shared} />
		{/if}
	</Sidebar.Content>
	<Sidebar.Footer>
		{#if session.me}
			<NavUser me={session.me} />
		{/if}
	</Sidebar.Footer>
</Sidebar.Root>
