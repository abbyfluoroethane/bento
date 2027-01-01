<script lang="ts">
	import Page from '#lib/components/page.svelte';
	import Section from '#lib/components/section.svelte';
	import { Skeleton } from '#lib/components/ui/skeleton/index.js';
	import ImagesTable from '#lib/components/images-table.svelte';
	import ErrorAlert from '#lib/components/error-alert.svelte';
	import { api } from '#lib/api.js';
	import { Poll } from '#lib/poll.svelte.js';
	import { setCrumbs } from '#lib/crumbs.svelte.js';

	setCrumbs({ label: 'Images' });
	const images = new Poll((signal) => api.images(signal), 60_000);
	$effect(images.start);
	const retired = $derived((images.value ?? []).filter((image) => image.retired).length);
	const available = $derived((images.value ?? []).length - retired);
</script>

<Page>
	<Section title="Images">
		{#snippet actions()}
			{#if images.value}
				<span class="text-xs text-muted-foreground">
					{available} available{#if retired}, {retired} retired{/if}
				</span>
			{/if}
		{/snippet}
{#if images.error}
				<ErrorAlert title="Failed to load images" message={images.error} retry={() => images.refresh()} />
			{:else if images.loading}
				<Skeleton class="h-32 w-full" />
			{:else}
				<ImagesTable images={images.value ?? []} />
			{/if}
</Section>
</Page>
