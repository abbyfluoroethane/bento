<script lang="ts">
	// Picks a user by name: a button that opens a searchable list of every
	// account, as the shadcn combobox is built (a popover over a command
	// list).
	import CaretUpDownIcon from 'phosphor-svelte/lib/CaretUpDown';
	import CheckIcon from 'phosphor-svelte/lib/Check';
	import * as Command from '#lib/components/ui/command/index.js';
	import * as Popover from '#lib/components/ui/popover/index.js';
	import { Button } from '#lib/components/ui/button/index.js';
	import { cn } from '#lib/utils.js';

	let {
		value = $bindable(''),
		names,
		loading = false
	}: {
		value?: string;
		/** The names to offer. */
		names: string[];
		loading?: boolean;
	} = $props();

	let open = $state(false);
</script>

<Popover.Root bind:open>
	<Popover.Trigger>
		{#snippet child({ props })}
			<Button
				{...props}
				variant="outline"
				role="combobox"
				aria-expanded={open}
				aria-label="User"
				class="min-w-0 flex-1 justify-between font-normal"
			>
				<span class={cn('truncate', value ? 'font-mono' : 'text-muted-foreground')}>
					{value || 'Choose a user'}
				</span>
				<CaretUpDownIcon class="opacity-50" />
			</Button>
		{/snippet}
	</Popover.Trigger>
	<Popover.Content class="w-(--bits-popover-anchor-width) min-w-56 p-0" align="start">
		<Command.Root>
			<Command.Input placeholder="Search users…" />
			<Command.List>
				<Command.Empty>{loading ? 'Loading…' : 'No users found.'}</Command.Empty>
				<Command.Group>
					{#each names as name (name)}
						<Command.Item
							value={name}
							class="font-mono"
							onSelect={() => {
								value = name;
								open = false;
							}}
						>
							<CheckIcon class={cn(value !== name && 'text-transparent')} />
							{name}
						</Command.Item>
					{/each}
				</Command.Group>
			</Command.List>
		</Command.Root>
	</Popover.Content>
</Popover.Root>
