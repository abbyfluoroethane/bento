<script lang="ts">
	import WebTerminal from '#lib/components/web-terminal.svelte';
	import CopyField from '#lib/components/copy-field.svelte';
	import { useVm } from '#lib/vm.svelte.js';
	import { session } from '#lib/session.svelte.js';

	const vmPage = useVm();
	const vm = $derived(vmPage.vm!);
</script>

<div class="flex flex-col gap-4">
	<WebTerminal {vm} />
	<div class="flex max-w-xl flex-col gap-1.5 text-sm">
		<span class="text-muted-foreground">
			Sessions end when you leave this page. Use <span class="font-mono">tmux</span> if you need
			one to persist.
		</span>
		<CopyField label="ssh command" value={session.ssh(vm.name)} />
	</div>
</div>
