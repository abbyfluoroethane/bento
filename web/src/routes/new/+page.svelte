<script lang="ts">
	// The create form. It offers an architecture only when
	// the fleet has more than one. Visibility is a second step:
	// creation always starts `off`.
	import { goto } from '$app/navigation';
	import { page } from '$app/state';
	import { toast } from 'svelte-sonner';
	import Page from '#lib/components/page.svelte';
	import * as Field from '#lib/components/ui/field/index.js';
	import * as Alert from '#lib/components/ui/alert/index.js';
	import TriangleAlertIcon from 'phosphor-svelte/lib/Warning';
	import * as Select from '#lib/components/ui/select/index.js';
	import * as RadioGroup from '#lib/components/ui/radio-group/index.js';
	import { Input } from '#lib/components/ui/input/index.js';
	import { Switch } from '#lib/components/ui/switch/index.js';
	import { Button } from '#lib/components/ui/button/index.js';
	import { Spinner } from '#lib/components/ui/spinner/index.js';
	import { Skeleton } from '#lib/components/ui/skeleton/index.js';
	import ErrorAlert from '#lib/components/error-alert.svelte';
	import InfoTip from '#lib/components/info-tip.svelte';
	import { api, message, type Arch, type CreateOptions, type Visibility } from '#lib/api.js';
	import { NAME_PATTERN } from '#lib/format.js';
	import { session } from '#lib/session.svelte.js';
	import { setCrumbs } from '#lib/crumbs.svelte.js';

	setCrumbs({ label: 'Overview', href: '/' }, { label: 'New VM' });

	let options = $state<CreateOptions | null>(null);
	let loadError = $state<string | null>(null);

	let name = $state('');
	let image = $state('');
	let arch = $state<'' | Arch>('');
	let vcpu = $state(2);
	let memoryGib = $state(2);
	let diskGib = $state(20);
	let nested = $state(false);
	let ksm = $state(true);
	let visibility = $state<Visibility>('off');
	let busy = $state(false);
	let submitError = $state<string | null>(null);

	async function load() {
		loadError = null;
		try {
			options = await api.createOptions();
			// The images page links here with an image chosen.
			const asked = page.url.searchParams.get('image');
			const first = [asked, options.defaults.image].find((name) => name && options?.images.includes(name));
			image = first ?? options.images[0] ?? '';
			vcpu = options.defaults.vcpu;
			memoryGib = options.defaults.memory_mib / 1024;
			diskGib = options.defaults.disk_gib;
		} catch (error) {
			loadError = message(error);
		}
	}
	void load();

	const nameError = $derived.by(() => {
		if (!name) return null;
		if (!NAME_PATTERN.test(name))
			return 'Use lower-case letters, digits, and hyphens, up to 63 characters. Start and end with a letter or digit.';
		if (options?.reserved_names.includes(name)) return `The name ${name} is reserved.`;
		if (session.instances.some((vm) => vm.name === name)) return 'You already have a VM with this name.';
		return null;
	});

	async function submit(event: SubmitEvent) {
		event.preventDefault();
		if (!name || nameError || !image) return;
		busy = true;
		submitError = null;
		try {
			const vm = await api.create({
				name,
				image,
				arch: arch || undefined,
				vcpu,
				memory_mib: Math.round(memoryGib * 1024),
				disk_gib: diskGib,
				nested,
				ksm
			});
			session.changed(vm);
			if (visibility !== 'off') {
				try {
					session.changed(await api.setVisibility(vm.uuid, visibility));
				} catch (error) {
					toast.warning(`Created ${vm.name}, but could not make it ${visibility}`, {
						description: message(error)
					});
				}
			}
			toast.success(`Created ${vm.name}`, { description: 'It is booting. This takes about a minute.' });
			await goto(`/vm/${vm.uuid}`);
		} catch (error) {
			submitError = message(error);
		} finally {
			busy = false;
		}
	}
</script>

<Page narrow>
	<div class="flex flex-col gap-6">
		<h1 class="text-2xl font-semibold">Create a new VM</h1>
		<div>
			{#if loadError}
				<ErrorAlert title="Could not load the form" message={loadError} retry={load} />
			{:else if !options}
				<div class="grid gap-4">
					{#each [0, 1, 2, 3] as i (i)}<Skeleton class="h-9 w-full" />{/each}
				</div>
			{:else if options.images.length === 0}
				<ErrorAlert
					title="No image is available"
					message="An operator must add an image to the configuration before anyone can create a VM."
				/>
			{:else}
				<form id="new-vm" onsubmit={submit}>
					<Field.Group>
						<Field.Field data-invalid={nameError ? true : undefined}>
							<Field.Label for="name">Name</Field.Label>
							<div class="relative">
								<Input
									id="name"
									bind:value={name}
									required
									autocomplete="off"
									spellcheck={false}
									class="font-mono"
									placeholder="my-vm"
									aria-invalid={nameError ? true : undefined}
								/>
								<!-- The instance domain, greyed, right after what is typed. An
								     invisible copy of the text, in the input's own face, size,
								     and padding (ui/input: px-2.5 text-xs), pushes it to the
								     right place. Keep the two in step. -->
								{#if session.me}
									<div
										class="pointer-events-none absolute inset-0 flex items-center overflow-hidden px-2.5 font-mono text-xs whitespace-pre"
										aria-hidden="true"
									>
										<span class="invisible">{name || 'my-vm'}</span>
										<span class="text-muted-foreground/70">.{session.me.instance_domain}</span>
									</div>
								{/if}
							</div>
							{#if nameError}<Field.Error>{nameError}</Field.Error>{/if}
						</Field.Field>

						<div class="grid gap-4 sm:grid-cols-2">
							<Field.Field>
								<Field.Label for="image">Image</Field.Label>
								<Select.Root type="single" bind:value={image}>
									<Select.Trigger id="image" class="w-full font-mono">{image || 'Choose an image'}</Select.Trigger>
									<Select.Content>
										{#each options.images as name (name)}
											<Select.Item value={name} class="font-mono">{name}</Select.Item>
										{/each}
									</Select.Content>
								</Select.Root>
							</Field.Field>
							{#if options.arches.length > 1}
								<Field.Field>
									<Field.Label for="arch">Architecture</Field.Label>
									<Select.Root type="single" bind:value={arch}>
										<Select.Trigger id="arch" class="w-full font-mono">{arch || 'Any'}</Select.Trigger>
										<Select.Content>
											<Select.Item value="">Any</Select.Item>
											{#each options.arches as a (a)}
												<Select.Item value={a} class="font-mono">{a}</Select.Item>
											{/each}
										</Select.Content>
									</Select.Root>
									<Field.Description>Any lets Bento pick a node with room.</Field.Description>
								</Field.Field>
							{/if}
						</div>

						<Field.Separator />
						<Field.Set>
							<Field.Legend class="text-lg! font-semibold">Resources</Field.Legend>
							<div class="grid gap-4 sm:grid-cols-3">
								<Field.Field>
									<Field.Label for="vcpu">vCPU</Field.Label>
									<Input id="vcpu" type="number" min="1" step="1" bind:value={vcpu} required />
								</Field.Field>
								<Field.Field>
									<Field.Label for="memory">Memory (GiB)</Field.Label>
									<Input id="memory" type="number" min="0.25" step="0.25" bind:value={memoryGib} required />
								</Field.Field>
								<Field.Field>
									<Field.Label for="disk">Disk (GiB)</Field.Label>
									<Input id="disk" type="number" min="1" step="1" bind:value={diskGib} required />
								</Field.Field>
							</div>
							<!-- No title, so the icon centers on the text instead of sitting on a
							     title row. -->
							<Alert.Root class="items-center">
								<TriangleAlertIcon />
								<Alert.Description>
									Only vCPU and memory can be dynamically allocated. Disk size can only grow.
								</Alert.Description>
							</Alert.Root>
						</Field.Set>

						<Field.Separator />
						<Field.Set>
							<Field.Legend class="text-lg! font-semibold">Visibility</Field.Legend>
							<RadioGroup.Root bind:value={visibility}>
								{#each [['off', 'Off', 'No website. ssh and the terminal still work.'], ['private', 'Private', 'Only you and people you share with.'], ['public', 'Public', 'Anyone with the link.']] as [value, label, hint] (value)}
									<Field.Field orientation="horizontal">
										<RadioGroup.Item value={value} id="vis-{value}" />
										<Field.Label for="vis-{value}" class="flex-wrap gap-x-2 font-normal">
											<span class="font-medium">{label}</span>
											<span class="text-muted-foreground">{hint}</span>
										</Field.Label>
									</Field.Field>
								{/each}
							</RadioGroup.Root>
						</Field.Set>

						<Field.Separator />
						<Field.Set>
							<Field.Legend class="text-lg! font-semibold">Advanced</Field.Legend>
							<Field.Field orientation="horizontal">
								<div class="flex flex-1 items-center gap-2">
									<Field.Label for="nested">Nested virtualization</Field.Label>
									<InfoTip label="nested virtualization" text="Allows you to run VMs inside of this VM." />
								</div>
								<Switch id="nested" bind:checked={nested} />
							</Field.Field>
							<Field.Field orientation="horizontal">
								<div class="flex flex-1 items-center gap-2">
									<Field.Label for="ksm">Memory sharing (KSM)</Field.Label>
									<InfoTip
										label="memory sharing"
										text="Share identical memory pages with other VMs. You should turn this off for workloads that need isolation. This setting cannot be changed later."
									/>
								</div>
								<Switch id="ksm" bind:checked={ksm} />
							</Field.Field>
						</Field.Set>

						{#if submitError}
							<ErrorAlert title="Could not create the VM" message={submitError} />
						{/if}
					</Field.Group>
				</form>
			{/if}
		</div>
		{#if options && options.images.length > 0}
			<div class="flex justify-end gap-2">
				<Button variant="outline" href="/">Cancel</Button>
				<Button type="submit" form="new-vm" disabled={busy || !name || !!nameError || !image}>
					{#if busy}<Spinner />{/if}
					Create VM
				</Button>
			</div>
		{/if}
	</div>
</Page>
