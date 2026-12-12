<script lang="ts">
	// The chart window, as the dashboard block picks its range: a toggle
	// group on wide cards and a select on narrow ones. The sampler holds a
	// day (SPEC 17.7).
	import * as Select from '#lib/components/ui/select/index.js';
	import * as ToggleGroup from '#lib/components/ui/toggle-group/index.js';

	let { value = $bindable(3600) }: { value?: number } = $props();

	const options = [
		{ seconds: 3600, label: '1 hour' },
		{ seconds: 6 * 3600, label: '6 hours' },
		{ seconds: 24 * 3600, label: '24 hours' }
	];
	const label = $derived(options.find((o) => o.seconds === value)?.label ?? '1 hour');
</script>

<ToggleGroup.Root
	type="single"
	bind:value={() => String(value), (v) => v && (value = Number(v))}
	variant="outline"
	class="hidden *:data-[slot=toggle-group-item]:px-4! @[767px]/card:flex"
>
	{#each options as option (option.seconds)}
		<ToggleGroup.Item value={String(option.seconds)}>{option.label}</ToggleGroup.Item>
	{/each}
</ToggleGroup.Root>
<Select.Root type="single" bind:value={() => String(value), (v) => (value = Number(v))}>
	<Select.Trigger size="sm" class="flex w-32 @[767px]/card:hidden" aria-label="Chart window">
		{label}
	</Select.Trigger>
	<Select.Content class="rounded-xl">
		{#each options as option (option.seconds)}
			<Select.Item value={String(option.seconds)} class="rounded-lg">{option.label}</Select.Item>
		{/each}
	</Select.Content>
</Select.Root>
