<script lang="ts">
	// The consent page. An app asked to act as the signed-in
	// person, and Bento sent the browser here to ask them. The answer goes
	// back to Bento, which sends the browser on to the app.
	import { page } from '$app/state';
	import { Button } from '#lib/components/ui/button/index.js';
	import { Skeleton } from '#lib/components/ui/skeleton/index.js';
	import { Spinner } from '#lib/components/ui/spinner/index.js';
	import { api, message, type McpRequest } from '#lib/api.js';

	const id = $derived(page.url.searchParams.get('request') ?? '');

	let request = $state<McpRequest | null>(null);
	let error = $state<string | null>(null);
	let answering = $state<'allow' | 'deny' | null>(null);

	$effect(() => {
		if (!id) {
			error = 'This request has expired. Start the connection again from your app.';
			return;
		}
		api.mcpRequest(id).then(
			(found) => (request = found),
			(e) => (error = message(e))
		);
	});

	// The app chose its name. Bento did not check it.
	const name = $derived(request?.client_name?.trim() || 'An app');

	async function answer(approve: boolean) {
		answering = approve ? 'allow' : 'deny';
		try {
			const { redirect } = await api.answerMcpRequest(id, approve);
			// Back to Bento's authorization endpoint, which sends the browser
			// on to the app with the answer.
			location.assign(redirect);
		} catch (e) {
			error = message(e);
			answering = null;
		}
	}
</script>

<svelte:head><title>Connect an app · Bento</title></svelte:head>

<main class="flex min-h-svh flex-col items-center justify-center gap-8 p-6">
	<span
		class="block h-7 bg-current"
		role="img"
		aria-label="bento"
		style="aspect-ratio: 722 / 136; mask: url('/assets/branding/wordmark.png') no-repeat center / contain; -webkit-mask: url('/assets/branding/wordmark.png') no-repeat center / contain;"
	></span>

	<div class="flex w-full max-w-sm flex-col gap-6">
		{#if error}
			<div class="flex flex-col gap-2 text-center">
				<h1 class="text-lg font-semibold">Can't connect this app</h1>
				<p class="text-sm text-muted-foreground">{error}</p>
			</div>
			<Button variant="outline" href="/">Go to Overview</Button>
		{:else if !request}
			<Skeleton class="h-40 w-full" />
		{:else}
			<div class="flex flex-col gap-2 text-center">
				<h1 class="text-lg font-semibold">Connect {name} to Bento?</h1>
				<p class="text-sm text-muted-foreground">
					{name} will be able to view, create, change, share and delete VMs as
					<span class="font-mono text-foreground">{request.user}</span>. It can also make their websites
					public.
				</p>
			</div>

			<dl class="flex flex-col gap-2 border-y py-4 text-sm">
				<div class="flex justify-between gap-4">
					<dt class="text-muted-foreground">Signed in as</dt>
					<dd class="font-mono">{request.user}</dd>
				</div>
				<div class="flex justify-between gap-4">
					<dt class="text-muted-foreground">Sends you back to</dt>
					<dd class="font-mono break-all">{request.redirect_host}</dd>
				</div>
			</dl>

			<div class="grid grid-cols-2 gap-3">
				<Button variant="outline" disabled={answering !== null} onclick={() => answer(false)}>
					{#if answering === 'deny'}<Spinner />{/if}
					Deny
				</Button>
				<Button disabled={answering !== null} onclick={() => answer(true)}>
					{#if answering === 'allow'}<Spinner />{/if}
					Allow
				</Button>
			</div>
			<p class="text-center text-xs text-muted-foreground">
				You can disconnect it at any time from your account settings.
			</p>
		{/if}
	</div>
</main>
