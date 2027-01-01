<script lang="ts">
	// The account tab: who you are, your SSH keys, how the dashboard looks, and sign-out.
	import KeyRoundIcon from 'phosphor-svelte/lib/Key';
	import LogOutIcon from 'phosphor-svelte/lib/SignOut';
	import PlugsIcon from 'phosphor-svelte/lib/PlugsConnected';
	import { toast } from 'svelte-sonner';
	import Page from '#lib/components/page.svelte';
	import Section from '#lib/components/section.svelte';
	import * as Field from '#lib/components/ui/field/index.js';
	import * as Item from '#lib/components/ui/item/index.js';
	import * as Empty from '#lib/components/ui/empty/index.js';
	import * as RadioGroup from '#lib/components/ui/radio-group/index.js';
	import * as ToggleGroup from '#lib/components/ui/toggle-group/index.js';
	import { Badge } from '#lib/components/ui/badge/index.js';
	import { Button } from '#lib/components/ui/button/index.js';
	import { Input } from '#lib/components/ui/input/index.js';
	import { Textarea } from '#lib/components/ui/textarea/index.js';
	import { Skeleton } from '#lib/components/ui/skeleton/index.js';
	import { Spinner } from '#lib/components/ui/spinner/index.js';
	import ConfirmDialog from '#lib/components/confirm-dialog.svelte';
	import ErrorAlert from '#lib/components/error-alert.svelte';
	import CopyField from '#lib/components/copy-field.svelte';
	import { api, message, signOut, type McpApp, type McpStatus, type SshKey } from '#lib/api.js';
	import { ago, date, gib, mib } from '#lib/format.js';
	import { session } from '#lib/session.svelte.js';
	import { appearance, modes, palettes, type Mode, type Palette } from '#lib/theme.js';
	import { setCrumbs } from '#lib/crumbs.svelte.js';

	setCrumbs({ label: 'Settings', href: '/settings' }, { label: 'Account' });

	let keys = $state<SshKey[] | null>(null);
	let keysError = $state<string | null>(null);
	let publicKey = $state('');
	let comment = $state('');
	let adding = $state(false);
	let removing = $state<SshKey | null>(null);

	async function loadKeys() {
		try {
			keys = await api.sshKeys();
			keysError = null;
		} catch (e) {
			keysError = message(e);
		}
	}
	void loadKeys();

	async function addKey(event: SubmitEvent) {
		event.preventDefault();
		adding = true;
		try {
			const key = await api.addSshKey(publicKey.trim(), comment.trim());
			toast.success('SSH key added', { description: key.fingerprint });
			publicKey = '';
			comment = '';
			await loadKeys();
		} catch (e) {
			toast.error('Failed to add SSH key', { description: message(e) });
		} finally {
			adding = false;
		}
	}

	// Apps connected through the MCP connector. The section is
	// there only when the operator has turned the connector on.
	let mcp = $state<McpStatus | null>(null);
	let apps = $state<McpApp[] | null>(null);
	let appsError = $state<string | null>(null);
	let disconnecting = $state<McpApp | null>(null);

	async function loadApps() {
		try {
			apps = (await api.mcpApps()).apps;
			appsError = null;
		} catch (e) {
			appsError = message(e);
		}
	}
	api.mcpStatus().then(
		(status) => {
			mcp = status;
			if (status.enabled) void loadApps();
		},
		// Without an answer the section stays hidden.
		() => (mcp = null)
	);

	const appName = (app: McpApp) => app.name?.trim() || 'Unnamed app';
	const connected = (app: McpApp) => ago(new Date(app.connected_at * 1000).toISOString());

	// Each palette in both modes, as a preview swatch.
	const swatches: Record<Palette, [string, string]> = {
		default: ['oklch(1 0 0)', 'oklch(0.145 0 0)'],
		catppuccin: ['hsl(220 23.08% 94.90%)', 'hsl(240 21.05% 14.90%)']
	};
	const accents: Record<Palette, [string, string]> = {
		default: ['oklch(0.205 0 0)', 'oklch(0.922 0 0)'],
		catppuccin: ['hsl(220 91.49% 53.92%)', 'hsl(217 91.87% 75.88%)']
	};
</script>

<Page>
	<Section title="Account" side>
	{#snippet actions()}{#if session.me?.operator}<Badge variant="secondary">operator</Badge>{/if}{/snippet}
<div class="flex max-w-2xl flex-col gap-4">
{#if session.me}
				{@const me = session.me}
				{@const usage = session.usage ?? me.usage}
				<dl class="grid gap-3 text-sm sm:grid-cols-2">
					<div><dt class="text-muted-foreground">User name</dt><dd class="font-mono">{me.user.name}</dd></div>
					<div><dt class="text-muted-foreground">Email</dt><dd>{me.user.email}</dd></div>
					<div><dt class="text-muted-foreground">Joined</dt><dd>{date(me.user.created_at)}</dd></div>
					<div>
						<dt class="text-muted-foreground">Provisioned</dt>
						<dd>
							{usage.instances} VMs · {usage.vcpu} vCPU · {mib(usage.memory_mib)} · {gib(usage.disk_gib)}
						</dd>
					</div>
				</dl>
			{:else}
				<Skeleton class="h-16 w-full" />
			{/if}
<div class="flex justify-end gap-2"><Button variant="outline" onclick={signOut}><LogOutIcon /> Sign out</Button></div>
</div>
</Section>

	<Section title="Appearance" side>
<div class="flex max-w-2xl flex-col gap-4">
<Field.Group>
				<Field.Set>
					<Field.Legend variant="label">Theme</Field.Legend>
					<RadioGroup.Root
						class="grid grid-cols-2 gap-3"
						bind:value={() => appearance.palette, (v) => (appearance.palette = v as Palette)}
					>
						{#each palettes as palette (palette.value)}
							<Field.Label for="palette-{palette.value}">
								<Field.Field orientation="horizontal">
									<Field.Content>
										<div class="flex gap-1.5" aria-hidden="true">
											{#each [0, 1] as m (m)}
												<span
													class="flex size-8 items-end justify-end rounded-md border p-1"
													style="background: {swatches[palette.value][m]}"
												>
													<span class="size-3 rounded-full" style="background: {accents[palette.value][m]}"></span>
												</span>
											{/each}
										</div>
										<Field.Title>{palette.label}</Field.Title>
										<Field.Description>
											{palette.value === 'catppuccin' ? 'Latte for light mode, Mocha for dark.' : 'The default neutral theme.'}
										</Field.Description>
									</Field.Content>
									<RadioGroup.Item value={palette.value} id="palette-{palette.value}" />
								</Field.Field>
							</Field.Label>
						{/each}
					</RadioGroup.Root>
				</Field.Set>
				<Field.Field>
					<Field.Label>Mode</Field.Label>
					<ToggleGroup.Root
						type="single"
						variant="outline"
						class="w-fit"
						bind:value={() => appearance.mode, (v) => v && (appearance.mode = v as Mode)}
					>
						{#each modes as m (m.value)}
							<ToggleGroup.Item value={m.value} class="px-4">{m.label}</ToggleGroup.Item>
						{/each}
					</ToggleGroup.Root>
					<Field.Description>System matches your device's appearance setting.</Field.Description>
				</Field.Field>
			</Field.Group>
</div>
</Section>

	<Section title="SSH keys" side>
<div class="flex max-w-2xl flex-col gap-6">
<div class="flex flex-col gap-2">
				{#if keysError}
					<ErrorAlert title="Failed to load your keys" message={keysError} retry={loadKeys} />
				{:else if !keys}
					<Skeleton class="h-14 w-full" />
				{:else if keys.length === 0}
					<Empty.Root class="border border-dashed">
						<Empty.Header>
							<Empty.Media variant="icon"><KeyRoundIcon /></Empty.Media>
							<Empty.Title>No keys</Empty.Title>
							<Empty.Description>Add a public key to connect to your VMs over SSH.</Empty.Description>
						</Empty.Header>
					</Empty.Root>
				{:else}
					<Item.Group class="gap-2">
						{#each keys as key (key.id)}
							<Item.Root variant="outline" size="sm">
								<Item.Media variant="icon"><KeyRoundIcon /></Item.Media>
								<Item.Content class="min-w-0">
									<Item.Title>{key.comment || 'no comment'}</Item.Title>
									<Item.Description class="truncate font-mono">{key.fingerprint}</Item.Description>
									<Item.Description>added {ago(key.created_at)}</Item.Description>
								</Item.Content>
								<Item.Actions>
									<Button size="sm" variant="outline" onclick={() => (removing = key)}>Remove</Button>
								</Item.Actions>
							</Item.Root>
						{/each}
					</Item.Group>
				{/if}
			</div>
			<form onsubmit={addKey}>
				<Field.Group>
					<Field.Field>
						<Field.Label for="public-key">Public key</Field.Label>
						<Textarea
							id="public-key"
							bind:value={publicKey}
							class="min-h-24 font-mono text-xs"
							placeholder="ssh-ed25519 AAAA… you@laptop"
							spellcheck={false}
							required
						/>
						<Field.Description>
							Paste the contents of your public key file, e.g.
							<span class="font-mono">~/.ssh/id_ed25519.pub</span>.
						</Field.Description>
					</Field.Field>
					<Field.Field>
						<Field.Label for="comment">Label</Field.Label>
						<Input id="comment" bind:value={comment} placeholder="Defaults to the key's comment" />
					</Field.Field>
					<Field.Field orientation="horizontal" class="justify-end">
						<Button type="submit" disabled={!publicKey.trim() || adding}>
							{#if adding}<Spinner />{/if}
							Add key
						</Button>
					</Field.Field>
				</Field.Group>
			</form>
</div>
</Section>

	{#if mcp?.enabled && mcp.url}
		<Section title="Connected apps" side>
			<div class="flex max-w-2xl flex-col gap-6">
				<Field.Field>
					<Field.Label>MCP server URL</Field.Label>
					<CopyField label="MCP server URL" value={mcp.url} />
					<Field.Description>
						Add this URL as a connector in Claude or another MCP app. You'll be asked to allow it here.
					</Field.Description>
				</Field.Field>
				<div class="flex flex-col gap-2">
					{#if appsError}
						<ErrorAlert title="Failed to load connected apps" message={appsError} retry={loadApps} />
					{:else if !apps}
						<Skeleton class="h-14 w-full" />
					{:else if apps.length === 0}
						<Empty.Root class="border border-dashed">
							<Empty.Header>
								<Empty.Media variant="icon"><PlugsIcon /></Empty.Media>
								<Empty.Title>No connected apps</Empty.Title>
							</Empty.Header>
						</Empty.Root>
					{:else}
						<Item.Group class="gap-2">
							{#each apps as app (app.client_id)}
								<Item.Root variant="outline" size="sm">
									<Item.Media variant="icon"><PlugsIcon /></Item.Media>
									<Item.Content class="min-w-0">
										<Item.Title>{appName(app)}</Item.Title>
										{#if app.redirect_host}
											<Item.Description class="truncate font-mono">{app.redirect_host}</Item.Description>
										{/if}
										<Item.Description>connected {connected(app)}</Item.Description>
									</Item.Content>
									<Item.Actions>
										<Button size="sm" variant="outline" onclick={() => (disconnecting = app)}>
											Disconnect
										</Button>
									</Item.Actions>
								</Item.Root>
							{/each}
						</Item.Group>
					{/if}
				</div>
			</div>
		</Section>
	{/if}

	<Section title="Command line" side>
<div class="flex max-w-2xl flex-col gap-4">
<CopyField label="help command" value="ssh {session.me?.base_domain ?? location.hostname} help" />
</div>
</Section>
</Page>

<ConfirmDialog
	destructive
	bind:open={
		() => removing !== null,
		(open) => {
			if (!open) removing = null;
		}
	}
	title="Remove this key?"
	action="Remove key"
	onConfirm={async () => {
		if (!removing) return;
		try {
			await api.removeSshKey(removing.id);
			toast.success('SSH key removed');
			await loadKeys();
		} catch (e) {
			toast.error('Failed to remove SSH key', { description: message(e) });
		}
	}}
>
	{#snippet description()}
		<span class="font-mono">{removing?.fingerprint}</span> will no longer be able to sign in over
		SSH.
	{/snippet}
</ConfirmDialog>

<ConfirmDialog
	destructive
	bind:open={
		() => disconnecting !== null,
		(open) => {
			if (!open) disconnecting = null;
		}
	}
	title="Disconnect {disconnecting ? appName(disconnecting) : 'this app'}?"
	action="Disconnect"
	onConfirm={async () => {
		if (!disconnecting) return;
		try {
			await api.disconnectMcpApp(disconnecting.client_id);
			toast.success('App disconnected');
			await loadApps();
		} catch (e) {
			toast.error('Failed to disconnect the app', { description: message(e) });
		}
	}}
>
	{#snippet description()}
		It will no longer be able to access your Bento account. You can connect it again later.
	{/snippet}
</ConfirmDialog>
