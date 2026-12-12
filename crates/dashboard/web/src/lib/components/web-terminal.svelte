<script lang="ts">
	// The web terminal (SPEC 17.6): ghostty-web joined to a guest SSH session
	// through a WebSocket. It is the same as `ssh`, not a serial console.
	import PlugIcon from 'phosphor-svelte/lib/Plug';
	import RotateCwIcon from 'phosphor-svelte/lib/ArrowClockwise';
	import { mode } from 'mode-watcher';
	import { Button } from '#lib/components/ui/button/index.js';
	import { Badge } from '#lib/components/ui/badge/index.js';
	import type { Instance } from '#lib/api.js';
	import { appearance } from '#lib/theme.js';
	import { confirm } from '#lib/confirm.svelte.js';

	let { vm }: { vm: Instance } = $props();

	// Close codes of SPEC 17.6.
	const NORMAL = 1000;
	const ABNORMAL = 1006;
	const ACCESS_ENDED = 1008;
	const FAILURE = 1011;
	const NOT_RUNNING = 4409;

	type Status = 'idle' | 'connecting' | 'connected' | 'closed';
	let status = $state<Status>('idle');
	let note = $state('');
	let button = $state<'start' | 'reconnect' | null>(null);
	let screen: HTMLDivElement;

	type Ghostty = typeof import('ghostty-web');
	let ghostty: Promise<Ghostty> | null = null;
	let socket: WebSocket | null = null;
	let term: InstanceType<Ghostty['Terminal']> | null = null;
	let generation = 0;
	const encoder = new TextEncoder();

	// Load the module and its WebAssembly parser once, on this tab only
	// (SPEC 17.6), and wait for the mono font: the terminal measures its
	// cells when it opens (SPEC 17.3).
	function load(): Promise<Ghostty> {
		ghostty ??= (async () => {
			const module = await import('ghostty-web');
			await Promise.all([
				module.init(),
				document.fonts?.load(`14px "IBM Plex Mono"`).catch(() => {})
			]);
			return module;
		})().catch((error) => {
			ghostty = null;
			throw error;
		});
		return ghostty;
	}

	// ghostty-web reads #rrggbb. The theme tokens are oklch or hsl, so let
	// the browser resolve each and a canvas write it as hex.
	function color(token: string): string {
		const probe = document.createElement('span');
		probe.style.color = `var(${token})`;
		screen.append(probe);
		const resolved = getComputedStyle(probe).color;
		probe.remove();
		const context = document.createElement('canvas').getContext('2d');
		if (!context) return resolved;
		context.fillStyle = '#000000';
		context.fillStyle = resolved;
		return context.fillStyle;
	}

	function theme() {
		return {
			foreground: color('--foreground'),
			background: color('--card'),
			cursor: color('--foreground'),
			cursorAccent: color('--card'),
			selectionBackground: color('--muted'),
			selectionForeground: color('--foreground')
		};
	}

	function describe(event: CloseEvent): string {
		const reason = (event.reason || '').trim().replace(/[.\s]+$/, '');
		switch (event.code) {
			case NORMAL:
				return reason ? `Session ended (exit code ${reason}).` : 'Session ended.';
			case NOT_RUNNING:
				return 'This VM is not running.';
			case ACCESS_ENDED:
				return 'You no longer have access to this VM.';
			case FAILURE:
				return reason ? `Failed to open a session: ${reason}.` : 'Failed to open a session.';
			case ABNORMAL:
				return 'Connection failed. Make sure you have access to this VM and try again.';
			default:
				return reason || `The connection closed (code ${event.code}).`;
		}
	}

	function close(reason: string) {
		const s = socket;
		socket = null;
		if (s && s.readyState < WebSocket.CLOSING) s.close(NORMAL, reason);
	}

	function dispose() {
		term?.dispose();
		term = null;
		screen?.replaceChildren();
	}

	async function connect(start: boolean) {
		const mine = ++generation;
		close('reconnect');
		dispose();
		button = null;
		status = 'connecting';
		note = start && vm.state !== 'running' ? `Starting ${vm.name}…` : 'Connecting…';

		let module: Ghostty;
		try {
			module = await load();
		} catch (error) {
			if (mine !== generation) return;
			status = 'closed';
			note = `Failed to load the terminal: ${error instanceof Error ? error.message : error}`;
			button = 'reconnect';
			return;
		}
		if (mine !== generation) return;

		// A new terminal per connection takes the current theme.
		const host = document.createElement('div');
		host.className = 'h-full w-full';
		screen.append(host);
		const t = new module.Terminal({
			fontFamily: '"IBM Plex Mono", ui-monospace, monospace',
			fontSize: 14,
			theme: theme(),
			cursorBlink: true,
			scrollback: 10000
		});
		const fit = new module.FitAddon();
		t.loadAddon(fit);
		t.open(host);
		fit.fit();
		fit.observeResize();
		term = t;

		// The first size goes in the URL. The server adds start only when the
		// URL asks, and the page asks only after a click (SPEC 17.6).
		const query = new URLSearchParams({ cols: String(t.cols), rows: String(t.rows) });
		if (start) query.set('start', '1');
		const scheme = location.protocol === 'https:' ? 'wss:' : 'ws:';
		const ws = new WebSocket(`${scheme}//${location.host}/vm/${encodeURIComponent(vm.uuid)}/terminal/ws?${query}`);
		ws.binaryType = 'arraybuffer';
		socket = ws;
		let sent = { cols: t.cols, rows: t.rows };
		const sendSize = (cols: number, rows: number) => {
			if (ws.readyState !== WebSocket.OPEN || (cols === sent.cols && rows === sent.rows)) return;
			sent = { cols, rows };
			ws.send(JSON.stringify({ type: 'resize', cols, rows }));
		};

		// Keyboard input goes as binary frames of raw bytes.
		t.onData((data: string) => {
			if (ws.readyState === WebSocket.OPEN) ws.send(encoder.encode(data));
		});
		t.onResize(({ cols, rows }: { cols: number; rows: number }) => sendSize(cols, rows));

		ws.addEventListener('open', () => {
			if (socket !== ws) return;
			status = 'connected';
			note = '';
			sendSize(t.cols, t.rows);
			t.focus();
		});
		ws.addEventListener('message', (event) => {
			if (socket === ws && event.data instanceof ArrayBuffer) t.write(new Uint8Array(event.data));
		});
		// No automatic reconnect (SPEC 17.6): say why, offer a button.
		ws.addEventListener('close', (event) => {
			if (socket !== ws) return;
			socket = null;
			t.options.disableStdin = true;
			status = 'closed';
			note = describe(event);
			button = event.code === NOT_RUNNING ? 'start' : 'reconnect';
		});
	}

	// A page load must not start a VM (SPEC 17.6): connect by itself only
	// when it runs.
	$effect(() => {
		if (vm.state === 'running') void connect(false);
		else {
			status = 'idle';
			note = `${vm.name} is ${vm.state}.`;
			button = 'start';
		}
		return () => {
			generation++;
			close('page left');
			dispose();
		};
	});

	// ghostty-web does not recolor an open terminal. A theme change takes
	// effect at the next connect; say so instead of reconnecting by surprise.
	let themeKey = $derived(`${appearance.palette}:${mode.current}`);
	let firstKey = '';
	let themeChanged = $state(false);
	$effect(() => {
		if (!firstKey) firstKey = themeKey;
		themeChanged = themeKey !== firstKey && status === 'connected';
	});
</script>

<svelte:window
	onpagehide={() => {
		generation++;
		close('page left');
	}}
/>

<div class="flex flex-col gap-3">
	<div class="flex flex-wrap items-center gap-2 text-sm">
		<Badge variant={status === 'connected' ? 'default' : 'outline'}>
			{status === 'connected' ? 'Connected' : status === 'connecting' ? 'Connecting' : 'Disconnected'}
		</Badge>
		<span class="text-muted-foreground" aria-live="polite">{note}</span>
		{#if themeChanged}
			<span class="text-muted-foreground">Reconnect to use the new theme.</span>
		{/if}
		<div class="ms-auto flex gap-2">
			{#if button === 'start'}
				<Button
					size="sm"
					onclick={() =>
						vm.state === 'running'
							? connect(true)
							: confirm.ask({
									title: `Start ${vm.name}?`,
									body: 'This VM will be started so the terminal can connect.',
									action: 'Start and connect',
									run: () => connect(true)
								})}
				>
					<PlugIcon />
					{vm.state === 'running' ? 'Connect' : 'Start and connect'}
				</Button>
			{:else if button === 'reconnect' || themeChanged}
				<Button size="sm" variant="outline" onclick={() => connect(vm.state !== 'running')}>
					<RotateCwIcon /> Reconnect
				</Button>
			{/if}
		</div>
	</div>
	<div
		bind:this={screen}
		class="h-[60vh] min-h-80 overflow-hidden rounded-lg border bg-card p-2"
		role="application"
		aria-label="Terminal for {vm.name}"
	></div>
</div>
