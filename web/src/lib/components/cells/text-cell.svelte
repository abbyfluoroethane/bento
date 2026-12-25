<script lang="ts">
	let { value, title }: { value: string; title?: string } = $props();
</script>

<span class="text-sm text-muted-foreground" {title}>{value}</span>
