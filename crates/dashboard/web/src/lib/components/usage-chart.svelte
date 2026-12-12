<script lang="ts">
	// One measured series over time (SPEC 17.7): a 2px line over a light
	// wash, hairline grid, round tick values, and a crosshair tooltip. One
	// hue for every chart, since each plots a single series.
	import { scaleUtc } from 'd3-scale';
	import { curveMonotoneX } from 'd3-shape';
	import { Area, AreaChart } from 'layerchart';
	import * as Chart from '#lib/components/ui/chart/index.js';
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

	const data = $derived(
		series.at.map((at, i) => ({ date: new Date(at * 1000), value: series.value[i] / scale }))
	);
	// The axis top is the ceiling, or the highest reading when one passes it,
	// so the line never leaves the plot.
	const top = $derived(Math.max(max, ...data.map((d) => d.value)));
	// Three ticks at round fractions of the ceiling: 0, half, all.
	const ticks = $derived([0, max / 2, max]);
	const chartConfig = { value: { label: '', color: 'var(--series)' } } satisfies Chart.ChartConfig;

	const nearStart = (d: Date) => {
		const first = +data[0].date;
		return +d - first < (+data[data.length - 1].date - first) * 0.1;
	};
	const clock = (d: Date) => d.toLocaleTimeString(undefined, { hour: 'numeric', minute: '2-digit' });
</script>

{#if data.length === 0}
	<div class="flex h-[140px] items-center justify-center text-xs text-muted-foreground">No readings yet</div>
{:else}
	<Chart.Container
		config={chartConfig}
		class="aspect-auto h-[140px] w-full min-w-0 overflow-hidden [&_.lc-grid-y-rule]:stroke-border [&_.lc-text]:fill-muted-foreground"
	>
		<AreaChart
			{data}
			x="date"
			xScale={scaleUtc()}
			yDomain={[0, top]}
			padding={{ top: 8, right: 28, bottom: 22, left: 48 }}
			series={[{ key: 'value', label, color: 'var(--series)' }]}
			props={{
				// A tick at or near the left edge would print over the bottom
				// value label, so that tick has no text.
				xAxis: { format: (d: Date) => (nearStart(d) ? '' : clock(d)), ticks: 4 },
				yAxis: { format: (v: number) => format(v), ticks }
			}}
		>
			{#snippet marks({ context })}
				{#each context.series.visibleSeries as s (s.key)}
					<Area
						seriesKey={s.key}
						curve={curveMonotoneX}
						{...s.props}
						fill="var(--series)"
						fillOpacity={0.1}
						line={{ class: 'stroke-2', stroke: 'var(--series)' }}
					/>
				{/each}
			{/snippet}
			{#snippet tooltip()}
				<Chart.Tooltip
					labelFormatter={(v: Date) =>
						v.toLocaleString(undefined, { month: 'short', day: 'numeric', hour: 'numeric', minute: '2-digit' })}
				>
					{#snippet formatter({ value })}
						<div class="flex w-full items-center justify-between gap-4">
							<span class="flex items-center gap-1.5 text-muted-foreground">
								<span class="h-0.5 w-3 bg-series"></span>{label}
							</span>
							<span class="font-medium text-foreground tabular-nums">{format(Number(value))}</span>
						</div>
					{/snippet}
				</Chart.Tooltip>
			{/snippet}
		</AreaChart>
	</Chart.Container>
{/if}
