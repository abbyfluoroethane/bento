<script lang="ts">
	// A value to copy, such as an ssh command or an address, in the mono face
	// (SPEC 17.3), with a copy button.
	import CopyIcon from 'phosphor-svelte/lib/Copy';
	import CheckIcon from 'phosphor-svelte/lib/Check';
	import * as InputGroup from '#lib/components/ui/input-group/index.js';
	import { copyText } from '#lib/format.js';
	import { toast } from 'svelte-sonner';

	let { value, label }: { value: string; label: string } = $props();
	let copied = $state(false);

	async function copy() {
		if (await copyText(value)) {
			copied = true;
			setTimeout(() => (copied = false), 1500);
		} else {
			toast.error("Couldn't copy to the clipboard. Select the text and copy it manually.");
		}
	}
</script>

<InputGroup.Root>
	<InputGroup.Input readonly {value} aria-label={label} class="font-mono" />
	<InputGroup.Addon align="inline-end">
		<InputGroup.Button size="icon-xs" onclick={copy} aria-label="Copy {label}">
			{#if copied}<CheckIcon />{:else}<CopyIcon />{/if}
		</InputGroup.Button>
	</InputGroup.Addon>
</InputGroup.Root>
