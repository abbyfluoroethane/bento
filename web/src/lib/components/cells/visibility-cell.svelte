<script lang="ts">
	import GlobeIcon from 'phosphor-svelte/lib/Globe';
	import LockIcon from 'phosphor-svelte/lib/Lock';
	import EyeOffIcon from 'phosphor-svelte/lib/EyeSlash';
	import { Badge } from '#lib/components/ui/badge/index.js';
	import type { Visibility } from '#lib/api.js';

	let { visibility }: { visibility: Visibility } = $props();
</script>

<Badge variant="outline" class="px-1.5 text-muted-foreground">
	{#if visibility === 'public'}<GlobeIcon />{:else if visibility === 'private'}<LockIcon />{:else}<EyeOffIcon />{/if}
	{visibility}
</Badge>
