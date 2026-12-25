<script lang="ts">
	import { page } from '$app/state';
	import VmShell from '#lib/components/vm-shell.svelte';
	import type { LayoutProps } from './$types';

	let { children }: LayoutProps = $props();
</script>

{#key page.params.uuid}
	<VmShell uuid={page.params.uuid!}>{@render children()}</VmShell>
{/key}
