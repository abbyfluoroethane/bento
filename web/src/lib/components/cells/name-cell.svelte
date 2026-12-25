<script lang="ts">
	import type { Instance } from '#lib/api.js';
	let { vm }: { vm: Instance } = $props();
</script>

<div class="flex flex-col">
	<a href="/vm/{vm.uuid}" class="font-mono font-medium hover:underline">{vm.name}</a>
	{#if vm.shared_with_me}
		<span class="text-xs text-muted-foreground">shared by {vm.owner}</span>
	{/if}
</div>
