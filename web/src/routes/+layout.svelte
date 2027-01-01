<script lang="ts">
	import './layout.css';
	import { ModeWatcher } from 'mode-watcher';
	import { Toaster } from '#lib/components/ui/sonner/index.js';
	import * as Sidebar from '#lib/components/ui/sidebar/index.js';
	import AppSidebar from '#lib/components/app-sidebar.svelte';
	import SiteHeader from '#lib/components/site-header.svelte';
	import ConfirmHost from '#lib/components/confirm-host.svelte';
	import { page } from '$app/state';
	import { session } from '#lib/session.svelte.js';
	import type { LayoutProps } from './$types';

	let { children }: LayoutProps = $props();

	// The consent page is one question from another app. It
	// stands alone, without the sidebar, so nothing on it is a way to
	// wander off before answering.
	const alone = $derived(page.url.pathname.replace(/\/$/, '') === '/authorize-app');

	$effect(() => {
		if (!alone) return session.start();
	});
</script>

<ModeWatcher />
<Toaster richColors closeButton />
<ConfirmHost />

{#if alone}
	{@render children()}
{:else}
<Sidebar.Provider
	style="--sidebar-width: calc(var(--spacing) * 72); --header-height: calc(var(--spacing) * 12);"
>
	<AppSidebar variant="inset" />
	<Sidebar.Inset>
		<SiteHeader />
		<div class="flex flex-1 flex-col">
			<div class="@container/main flex flex-1 flex-col gap-2">
				{@render children()}
			</div>
		</div>
	</Sidebar.Inset>
</Sidebar.Provider>
{/if}
