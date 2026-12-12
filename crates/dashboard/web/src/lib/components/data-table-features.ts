import {
	columnVisibilityFeature,
	createPaginatedRowModel,
	rowPaginationFeature,
	tableFeatures
} from '@tanstack/svelte-table';

// The instance table filters and sorts its rows before the table sees them
// (by name, SPEC 17.4), so it registers only paging and column visibility.
export const features = tableFeatures({
	columnVisibilityFeature,
	rowPaginationFeature,
	paginatedRowModel: createPaginatedRowModel()
});

export type InstanceTableFeatures = typeof features;
