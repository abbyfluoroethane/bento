<script lang="ts">
	import WebTerminal from '#lib/components/web-terminal.svelte';
	import CopyField from '#lib/components/copy-field.svelte';
	import { useVm } from '#lib/vm.svelte.js';
	import { session } from '#lib/session.svelte.js';

	const vmPage = useVm();
	const vm = $derived(vmPage.vm!);
	// Keyed on the state so a VM that comes up offers to connect, but not on
	// every poll.
	const running = $derived(vm.state === 'running');
</script>

<div class="flex flex-col gap-4">
	{#key running}
		<WebTerminal {vm} />
	{/key}
	<div class="flex max-w-xl flex-col gap-1.5 text-sm">
		<span class="text-muted-foreground">
			Sessions end when you leave this page. Use <span class="font-mono">tmux</span> if you need
			one to persist.
		</span>
		<CopyField label="ssh command" value={session.ssh(vm.name)} />
	</div>
</div>
