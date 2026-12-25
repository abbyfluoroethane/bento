<script lang="ts">
	// Picks a share level. Each option names the level and, in lighter text,
	// what it opens. With `none`, the first option is no access at all.
	import * as Select from '#lib/components/ui/select/index.js';
	import type { Access } from '#lib/api.js';
	import { levelLabel, levels } from '#lib/levels.js';

	let {
		value,
		onChange,
		none,
		onRemove,
		label,
		disabled = false,
		class: className = 'w-36'
	}: {
		value: Access | null;
		onChange: (level: Access | null) => void;
		/** The text for "no access". Leave it out to require a level. */
		none?: string;
		/** Adds "Remove access" at the end of the list, as a share menu has. */
		onRemove?: () => void;
		/** The accessible name of the control. */
		label: string;
		disabled?: boolean;
		class?: string;
	} = $props();
</script>

<Select.Root
	type="single"
	{disabled}
	bind:value={
		(): string => value ?? 'none',
		(next: string) => {
			if (next === 'remove') onRemove?.();
			else onChange(next === 'none' ? null : (next as Access));
		}
	}
>
	<Select.Trigger size="sm" class={className} aria-label={label}>
		{value ? levelLabel(value) : none}
	</Select.Trigger>
	<Select.Content align="end" class="min-w-72">
		{#if none}
			<Select.Item value="none" label={none}>{none}</Select.Item>
			<Select.Separator />
		{/if}
		{#each levels as level (level.value)}
			<Select.Item value={level.value} label={level.label}>
				<span class="font-medium">{level.label}</span>
				<span class="text-muted-foreground">{level.grants}</span>
			</Select.Item>
		{/each}
		{#if onRemove}
			<Select.Separator />
			<Select.Item value="remove" label="Remove access" class="text-destructive">Remove access</Select.Item>
		{/if}
	</Select.Content>
</Select.Root>
