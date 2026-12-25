<script lang="ts">
	// The appearance choices as menu radio groups, shared by the user menu
	// and the header's theme button.
	import * as DropdownMenu from '#lib/components/ui/dropdown-menu/index.js';
	import { appearance, modes, palettes, type Mode, type Palette } from '#lib/theme.js';
</script>

<DropdownMenu.Label>Theme</DropdownMenu.Label>
<DropdownMenu.RadioGroup
	bind:value={() => appearance.palette, (value) => (appearance.palette = value as Palette)}
>
	{#each palettes as palette (palette.value)}
		<DropdownMenu.RadioItem value={palette.value}>{palette.label}</DropdownMenu.RadioItem>
	{/each}
</DropdownMenu.RadioGroup>
<DropdownMenu.Separator />
<DropdownMenu.Label>Mode</DropdownMenu.Label>
<DropdownMenu.RadioGroup
	bind:value={() => appearance.mode, (value) => (appearance.mode = value as Mode)}
>
	{#each modes as mode (mode.value)}
		<DropdownMenu.RadioItem value={mode.value}>{mode.label}</DropdownMenu.RadioItem>
	{/each}
</DropdownMenu.RadioGroup>
