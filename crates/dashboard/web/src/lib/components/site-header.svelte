<script lang="ts">
	import SunIcon from 'phosphor-svelte/lib/Sun';
	import MoonIcon from 'phosphor-svelte/lib/Moon';
	import * as Sidebar from '#lib/components/ui/sidebar/index.js';
	import * as Breadcrumb from '#lib/components/ui/breadcrumb/index.js';
	import * as DropdownMenu from '#lib/components/ui/dropdown-menu/index.js';
	import { Button } from '#lib/components/ui/button/index.js';
	import { Separator } from '#lib/components/ui/separator/index.js';
	import AppearanceItems from './appearance-items.svelte';
	import { crumbs } from '#lib/crumbs.svelte.js';
</script>

<header
	class="flex h-(--header-height) shrink-0 items-center gap-2 border-b transition-[width,height] ease-linear group-has-data-[collapsible=icon]/sidebar-wrapper:h-(--header-height)"
>
	<div class="flex w-full items-center gap-1 px-4 lg:gap-2 lg:px-6">
		<Sidebar.Trigger class="-ms-1" />
		<Separator orientation="vertical" class="mx-2 data-vertical:h-4 data-vertical:self-auto" />
		<Breadcrumb.Root>
			<Breadcrumb.List>
				{#each crumbs.items as crumb, i (i)}
					{#if i > 0}<Breadcrumb.Separator />{/if}
					<Breadcrumb.Item>
						{#if crumb.href && i < crumbs.items.length - 1}
							<Breadcrumb.Link href={crumb.href}>{crumb.label}</Breadcrumb.Link>
						{:else}
							<Breadcrumb.Page class={crumb.mono ? 'font-mono' : ''}>{crumb.label}</Breadcrumb.Page>
						{/if}
					</Breadcrumb.Item>
				{/each}
			</Breadcrumb.List>
		</Breadcrumb.Root>
		<div class="ms-auto flex items-center gap-2">
			<DropdownMenu.Root>
				<DropdownMenu.Trigger>
					{#snippet child({ props })}
						<Button {...props} variant="ghost" size="icon" aria-label="Appearance">
							<SunIcon class="scale-100 rotate-0 transition-all dark:scale-0 dark:-rotate-90" />
							<MoonIcon
								class="absolute scale-0 rotate-90 transition-all dark:scale-100 dark:rotate-0"
							/>
						</Button>
					{/snippet}
				</DropdownMenu.Trigger>
				<DropdownMenu.Content align="end" class="min-w-44">
					<AppearanceItems />
				</DropdownMenu.Content>
			</DropdownMenu.Root>
		</div>
	</div>
</header>
