<script lang="ts" module>
	export interface Fact {
		label: string;
		value: string;
		/** A value to type, copy, or compare, in the mono face (SPEC 17.3). */
		mono?: boolean;
		/** Offers a copy button. */
		copy?: boolean;
		/** Makes the value a link. */
		href?: string;
	}
</script>

<script lang="ts">
	// A short list of facts under a heading: name on the left, value on the
	// right, a hairline between rows. Values a user copies get a button.
	import CopyIcon from 'phosphor-svelte/lib/Copy';
	import CheckIcon from 'phosphor-svelte/lib/Check';
	import { copyText } from '#lib/format.js';

	let { title, facts }: { title: string; facts: Fact[] } = $props();
	let copied = $state<string | null>(null);

	async function copy(fact: Fact) {
		if (await copyText(fact.value)) {
			copied = fact.label;
			setTimeout(() => (copied = null), 1500);
		}
	}
</script>

<div class="flex min-w-0 flex-col">
	<h3 class="pb-3 text-base font-semibold">{title}</h3>
	<dl class="flex flex-col divide-y border-y text-xs">
		{#each facts as fact (fact.label)}
			<div class="flex items-center justify-between gap-4 py-2">
				<dt class="shrink-0 text-muted-foreground">{fact.label}</dt>
				<dd class="flex min-w-0 items-center gap-1.5 {fact.mono ? 'font-mono' : ''}">
					{#if fact.href}
						<a href={fact.href} target="_blank" rel="noopener" class="truncate underline underline-offset-2">{fact.value}</a>
					{:else}
						<span class="truncate" title={fact.value}>{fact.value}</span>
					{/if}
					{#if fact.copy}
						<button
							type="button"
							class="shrink-0 text-muted-foreground hover:text-foreground"
							aria-label="Copy {fact.label}"
							onclick={() => copy(fact)}
						>
							{#if copied === fact.label}<CheckIcon class="size-3.5" />{:else}<CopyIcon class="size-3.5" />{/if}
						</button>
					{/if}
				</dd>
			</div>
		{/each}
	</dl>
</div>
