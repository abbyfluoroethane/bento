<script module lang="ts">
	const HEIGHT = 140;
	const PAD = { top: 8, right: 28, bottom: 22, left: 48 };
	const PLOT_H = HEIGHT - PAD.top - PAD.bottom;
	const clock = new Intl.DateTimeFormat(undefined, { hour: 'numeric', minute: '2-digit' });
	const stamp = new Intl.DateTimeFormat(undefined, { month: 'short', day: 'numeric', hour: 'numeric', minute: '2-digit' });
	// Round time steps in seconds, for about four ticks on any window.
	const STEPS = [1, 5, 15, 30, 60, 300, 900, 1800, 3600, 10800, 21600, 43200, 86400, 172800, 604800];

	/** The 1, 2 or 5 × 10ⁿ step that splits `span` into about `count` parts. */
	function roundStep(span: number, count: number) {
		const step = span / count;
		const power = 10 ** Math.floor(Math.log10(step));
		const error = step / power;
		return power * (error >= Math.sqrt(50) ? 10 : error >= Math.sqrt(10) ? 5 : error >= Math.SQRT2 ? 2 : 1);
	}

	function timeTicks(start: number, end: number) {
		const target = (end - start) / 4;
		let i = STEPS.findIndex((s) => s > target);
		if (i < 0) i = STEPS.length - 1;
		else if (i > 0 && target / STEPS[i - 1] < STEPS[i] / target) i--;
		const step = STEPS[i];
		const ticks: number[] = [];
		for (let t = Math.ceil(start / step) * step; t <= end; t += step) ticks.push(t);
		return ticks;
	}

	/** A monotone cubic path (Steffen), which never overshoots the readings. */
	function curve(p: [number, number][]) {
		const n = p.length;
		if (n < 3) return 'M' + p.join('L') + (n === 1 ? 'Z' : '');
		const h = (i: number) => p[i + 1][0] - p[i][0];
		const s = (i: number) => (p[i + 1][1] - p[i][1]) / (h(i) || 1);
		const m = p.map((_, i) => {
			if (i === 0 || i === n - 1) return 0;
			const mean = (s(i - 1) * h(i) + s(i) * h(i - 1)) / (h(i - 1) + h(i));
			return (Math.sign(s(i - 1)) + Math.sign(s(i))) * Math.min(Math.abs(s(i - 1)), Math.abs(s(i)), Math.abs(mean) / 2) || 0;
		});
		m[0] = (3 * s(0) - m[1]) / 2;
		m[n - 1] = (3 * s(n - 2) - m[n - 2]) / 2;
		let d = `M${p[0]}`;
		for (let i = 0; i < n - 1; i++) {
			const [x0, y0] = p[i];
			const [x1, y1] = p[i + 1];
			const dx = (x1 - x0) / 3;
			d += `C${x0 + dx},${y0 + dx * m[i]},${x1 - dx},${y1 - dx * m[i + 1]},${x1},${y1}`;
		}
		return d;
	}
</script>

<script lang="ts">
	// One measured series over time: a 2px line over a light
	// wash, hairline grid, round tick values, and a hover readout. One
	// hue for every chart, since each plots a single series.
	import { fade } from 'svelte/transition';
	import type { Series } from '#lib/api.js';

	let {
		series,
		label,
		format,
		max,
		scale = 1
	}: {
		series: Series;
		label: string;
		/** Formats a plotted value, for the axis and the tooltip. */
		format: (value: number) => string;
		/** The ceiling of the value axis, in plotted units. */
		max: number;
		/** Divides each reading, so the axis counts in round units (GiB, not MiB). */
		scale?: number;
	} = $props();

	let width = $state(0);
	const plotW = $derived(Math.max(width - PAD.left - PAD.right, 0));
	const values = $derived(series.value.map((v) => v / scale));
	const start = $derived(series.at[0]);
	const end = $derived(series.at[series.at.length - 1]);
	const x = $derived((t: number) => (end > start ? (t - start) / (end - start) : 0.5) * plotW);
	// The axis top is the ceiling, or the highest reading when one passes it,
	// so the line never leaves the plot; then rounded up to a round value.
	const top = $derived.by(() => {
		let top = Math.max(max, ...values) || 1;
		for (let i = 0; i < 3; i++) top = Math.ceil(top / roundStep(top, 10) - 1e-9) * roundStep(top, 10);
		return top;
	});
	const y = $derived((v: number) => PLOT_H * (1 - v / top));
	const grid = $derived.by(() => {
		const step = roundStep(top, 4);
		return Array.from({ length: Math.floor(top / step + 1e-9) + 1 }, (_, i) => i * step);
	});
	const points = $derived(series.at.map((t, i): [number, number] => [x(t), y(values[i])]));
	const line = $derived(points.length ? curve(points) : '');

	let hover = $state<{ i: number; px: number; py: number } | null>(null);
	let tipW = $state(0);
	let tipH = $state(0);
	const at = $derived(hover && hover.i < points.length ? hover.i : null);
	// The readout follows the pointer, and flips to stay inside the chart.
	const tip = $derived.by(() => {
		if (!hover) return { left: 0, top: 0 };
		const { px, py } = hover;
		const left = px + 10 + tipW > width ? px - 10 - tipW : px + 10;
		const above = py + 10 + tipH > HEIGHT ? py - 10 - tipH : py + 10;
		return {
			left: Math.max(PAD.left, Math.min(left, width - tipW)),
			top: Math.max(PAD.top, Math.min(above, HEIGHT - tipH))
		};
	});

	function track(event: PointerEvent) {
		const box = (event.currentTarget as Element).getBoundingClientRect();
		const px = event.clientX - box.left;
		const py = event.clientY - box.top;
		const mx = px - PAD.left;
		if (mx < 0 || mx > plotW || py < PAD.top || py > PAD.top + PLOT_H || !points.length) {
			hover = null;
			return;
		}
		let i = 0;
		while (i < points.length - 1 && Math.abs(points[i + 1][0] - mx) <= Math.abs(points[i][0] - mx)) i++;
		hover = { i, px, py };
	}
</script>

{#if values.length === 0}
	<div class="flex h-[140px] items-center justify-center text-xs text-muted-foreground">No readings yet</div>
{:else}
	<div class="relative min-w-0">
		<div
			class="h-[140px] w-full touch-pan-y overflow-hidden text-xs"
			role="presentation"
			bind:clientWidth={width}
			onpointermove={track}
			onpointerdown={track}
			onpointerleave={() => (hover = null)}
		>
			{#if width}
				<svg {width} height={HEIGHT} role="img" aria-label={label}>
					<g transform="translate({PAD.left}, {PAD.top})">
						{#each grid as v (v)}
							<line class="stroke-border/50" x2={plotW} y1={y(v)} y2={y(v)} />
						{/each}
						<path d={line} class="stroke-2" stroke="var(--series)" fill="none" />
						<path d="{line}L{x(end)},{PLOT_H}L{x(start)},{PLOT_H}Z" fill="var(--series)" fill-opacity="0.1" />
						{#each [0, max / 2, max] as v}
							<text class="fill-muted-foreground" x="-4" y={y(v)} dy="3.5" text-anchor="end">{format(v)}</text>
						{/each}
						{#each timeTicks(start, end) as t (t)}
							<!-- A tick at or near the left edge would print over the bottom value label. -->
							{#if t - start >= (end - start) * 0.1}
								<text class="fill-muted-foreground" x={x(t)} y={PLOT_H + 13} text-anchor="middle">{clock.format(t * 1000)}</text>
							{/if}
						{/each}
						{#if at !== null}
							<circle cx={points[at][0]} cy={points[at][1]} r="4" fill="var(--series)" />
						{/if}
					</g>
				</svg>
			{/if}
		</div>
		{#if at !== null}
			<div
				class="pointer-events-none absolute z-50 grid min-w-32 items-start gap-1.5 rounded-lg border border-border/50 bg-background px-2.5 py-1.5 text-xs whitespace-nowrap shadow-xl transition-[left,top] duration-150 ease-out"
				style:left="{tip.left}px"
				style:top="{tip.top}px"
				bind:offsetWidth={tipW}
				bind:offsetHeight={tipH}
				transition:fade={{ duration: 100 }}
			>
				<div class="font-medium">{stamp.format(series.at[at] * 1000)}</div>
				<div class="flex w-full items-center justify-between gap-4">
					<span class="flex items-center gap-1.5 text-muted-foreground">
						<span class="h-0.5 w-3 bg-series"></span>{label}
					</span>
					<span class="font-medium text-foreground tabular-nums">{format(values[at])}</span>
				</div>
			</div>
		{/if}
	</div>
{/if}
