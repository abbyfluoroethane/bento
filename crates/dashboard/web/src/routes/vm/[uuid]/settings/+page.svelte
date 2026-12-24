<script lang="ts">
	// Everything an owner can change about a VM: name, size, website, port,
	// and a copy (SPEC 18.1 `rename`, `resize`, `visibility`, `port`, `cp`).
	import { goto } from '$app/navigation';
	import { toast } from 'svelte-sonner';
	import Section from '#lib/components/section.svelte';
	import * as Field from '#lib/components/ui/field/index.js';
	import * as Select from '#lib/components/ui/select/index.js';
	import { Input } from '#lib/components/ui/input/index.js';
	import { Switch } from '#lib/components/ui/switch/index.js';
	import { Button } from '#lib/components/ui/button/index.js';
	import { Spinner } from '#lib/components/ui/spinner/index.js';
	import ConfirmDialog from '#lib/components/confirm-dialog.svelte';
	import { api, message, type Instance, type Visibility } from '#lib/api.js';
	import { NAME_PATTERN } from '#lib/format.js';
	import { useVm } from '#lib/vm.svelte.js';
	import { session } from '#lib/session.svelte.js';
	import { confirm } from '#lib/confirm.svelte.js';

	const vmPage = useVm();
	const vm = $derived(vmPage.vm!);

	// Each form starts from the VM and resets when the VM changes under it.
	let newName = $state('');
	let vcpu = $state(0);
	let memoryGib = $state(0);
	let diskGib = $state(0);
	let nested = $state(false);
	let visibility = $state<Visibility>('off');
	let port = $state(80);
	let copyName = $state('');
	let copyDisk = $state(0);
	let seen = '';
	$effect(() => {
		const key = JSON.stringify([vm.name, vm.vcpu, vm.memory_mib, vm.disk_gib, vm.nested, vm.visibility, vm.http_port]);
		if (key === seen) return;
		seen = key;
		newName = vm.name;
		vcpu = vm.vcpu;
		memoryGib = vm.memory_mib / 1024;
		diskGib = vm.disk_gib;
		nested = vm.nested;
		visibility = vm.visibility;
		port = vm.http_port;
		copyDisk = vm.disk_gib;
	});

	let busy = $state<string | null>(null);
	let confirmRename = $state(false);
	let confirmResources = $state(false);
	let confirmClone = $state(false);

	const nameError = $derived(
		newName && newName !== vm.name && !NAME_PATTERN.test(newName)
			? 'Names can only contain lowercase letters, numbers, and hyphens (63 characters max).'
			: null
	);
	const generalChanged = $derived(
		(newName !== vm.name && !!newName) || visibility !== vm.visibility || port !== vm.http_port
	);

	const up = $derived(vm.state !== 'stopped');
	const renaming = $derived(newName !== vm.name && !!newName);

	// A rename needs the VM down. So stop, change, and start again. The start
	// runs even when the change fails, so a refused change leaves the VM up.
	async function whileStopped(change: () => Promise<Instance>) {
		const wasUp = up;
		if (wasUp) await api.action(vm.uuid, 'stop');
		try {
			vmPage.set(await change());
		} finally {
			if (wasUp) await api.action(vm.uuid, 'start');
			void vmPage.refresh();
		}
	}

	// Applies only what changed. The website and the port take effect at
	// once; the rename goes last and is the part that needs the VM down.
	async function applyGeneral() {
		busy = 'general';
		try {
			if (visibility !== vm.visibility) vmPage.set(await api.setVisibility(vm.uuid, visibility));
			if (port !== vm.http_port) vmPage.set(await api.setPort(vm.uuid, port));
			if (renaming) await whileStopped(() => api.rename(vm.uuid, newName));
			toast.success('Changes applied');
		} catch (error) {
			toast.error('Failed to apply changes', { description: message(error) });
		} finally {
			busy = null;
		}
	}

	async function applyResources() {
		busy = 'resize';
		try {
			// The server restarts a running VM around the change, so it comes
			// back even when this page is closed meanwhile.
			vmPage.set(
				await api.resize(vm.uuid, {
					vcpu,
					memory_mib: Math.round(memoryGib * 1024),
					disk_gib: diskGib,
					nested,
					restart: true
				})
			);
			toast.success('Changes applied');
		} catch (error) {
			toast.error('Failed to apply changes', { description: message(error) });
		} finally {
			busy = null;
		}
	}

	const sizeChanged = $derived(
		vcpu !== vm.vcpu || Math.round(memoryGib * 1024) !== vm.memory_mib || diskGib !== vm.disk_gib || nested !== vm.nested
	);
	const copyError = $derived(copyName && !NAME_PATTERN.test(copyName) ? 'Names can only contain lowercase letters, numbers, and hyphens.' : null);

	// A clone reads the disk, so the source must be down while it runs
	// (SPEC 14.2). A running source is stopped, cloned, and started again.
	async function clone() {
		busy = 'copy';
		const wasUp = up;
		try {
			if (wasUp) await api.action(vm.uuid, 'stop');
			let copy: Instance;
			try {
				copy = await api.copy(vm.uuid, copyName, copyDisk > vm.disk_gib ? copyDisk : undefined);
			} finally {
				if (wasUp) await api.action(vm.uuid, 'start');
			}
			session.changed(copy);
			toast.success(`Created ${copy.name} from ${vm.name}`);
			await goto(`/vm/${copy.uuid}`);
		} catch (error) {
			toast.error('Failed to clone VM', { description: message(error) });
			void vmPage.refresh();
		} finally {
			busy = null;
		}
	}

	function submitClone(event: SubmitEvent) {
		event.preventDefault();
		if (up) confirmClone = true;
		else
			confirm.ask({
				title: `Clone ${vm.name}?`,
				body: `A new VM named ${copyName} will be created from this VM's disk.`,
				action: 'Create',
				run: clone
			});
	}
</script>

<Section title="General" side>
	<div class="flex max-w-xl flex-col gap-4">
		<Field.Group>
			<Field.Field data-invalid={nameError ? true : undefined}>
				<Field.Label for="rename">Name</Field.Label>
				<Input id="rename" bind:value={newName} class="font-mono" autocomplete="off" />
				{#if nameError}<Field.Error>{nameError}</Field.Error>{/if}
			</Field.Field>
			<div class="grid gap-4 sm:grid-cols-2">
				<Field.Field>
					<Field.Label for="visibility">Visibility</Field.Label>
					<Select.Root type="single" bind:value={visibility}>
						<Select.Trigger id="visibility" class="w-full capitalize">{visibility}</Select.Trigger>
						<Select.Content>
							<Select.Item value="off">Off</Select.Item>
							<Select.Item value="private">Private</Select.Item>
							<Select.Item value="public">Public</Select.Item>
						</Select.Content>
					</Select.Root>
				</Field.Field>
				<Field.Field>
					<Field.Label for="port">HTTP port</Field.Label>
					<Input id="port" type="number" min="1" max="65535" bind:value={port} class="font-mono" />
				</Field.Field>
			</div>
		</Field.Group>
		<div class="flex justify-end">
			<Button
				disabled={!generalChanged || !!nameError || port < 1 || port > 65535 || busy !== null}
				onclick={() =>
					renaming
						? (confirmRename = true)
						: confirm.ask({
								title: `Apply changes to ${vm.name}?`,
								body: 'Visibility and HTTP port changes take effect immediately.',
								action: 'Apply',
								run: applyGeneral
							})}
			>
				{#if busy === 'general'}<Spinner />{/if}
				Apply
			</Button>
		</div>
	</div>
</Section>

<Section title="Resources" side>
	<div class="flex max-w-xl flex-col gap-4">
		<Field.Group>
			<div class="grid gap-4 sm:grid-cols-3">
				<Field.Field>
					<Field.Label for="vcpu">vCPU</Field.Label>
					<Input id="vcpu" type="number" min="1" bind:value={vcpu} />
				</Field.Field>
				<Field.Field>
					<Field.Label for="memory">Memory (GiB)</Field.Label>
					<Input id="memory" type="number" min="0.25" step="0.25" bind:value={memoryGib} />
				</Field.Field>
				<Field.Field>
					<Field.Label for="disk">Disk (GiB)</Field.Label>
					<Input id="disk" type="number" min={vm.disk_gib} bind:value={diskGib} />
				</Field.Field>
			</div>
			<Field.Field orientation="horizontal">
				<Field.Label for="nested" class="flex-1">Nested virtualization</Field.Label>
				<Switch id="nested" bind:checked={nested} />
			</Field.Field>
			<Field.Field orientation="horizontal">
				<Field.Label for="ksm" class="flex-1">Memory sharing (KSM)</Field.Label>
				<Switch id="ksm" checked={vm.ksm} disabled />
			</Field.Field>
		</Field.Group>
		<div class="flex justify-end">
			<Button
				disabled={!sizeChanged || diskGib < vm.disk_gib || busy !== null}
				onclick={() =>
					up
						? (confirmResources = true)
						: confirm.ask({
								title: `Apply changes to ${vm.name}?`,
								body: 'The new resources will be used the next time this VM starts.',
								action: 'Apply',
								run: applyResources
							})}
			>
				{#if busy === 'resize'}<Spinner />{/if}
				Apply
			</Button>
		</div>
	</div>
</Section>

<Section title="Clone VM" side>
	<form onsubmit={submitClone} class="flex max-w-xl flex-col gap-4">
		<div class="grid gap-4 sm:grid-cols-2">
			<Field.Field data-invalid={copyError ? true : undefined}>
				<Field.Label for="copy-name">Name of the clone</Field.Label>
				<Input id="copy-name" bind:value={copyName} class="font-mono" autocomplete="off" placeholder="{vm.name}-clone" />
				{#if copyError}<Field.Error>{copyError}</Field.Error>{/if}
			</Field.Field>
			<Field.Field>
				<Field.Label for="copy-disk">Disk (GiB)</Field.Label>
				<Input id="copy-disk" type="number" min={vm.disk_gib} bind:value={copyDisk} />
			</Field.Field>
		</div>
		<div class="flex justify-end">
			<Button type="submit" disabled={!copyName || !!copyError || copyDisk < vm.disk_gib || busy !== null}>
				{#if busy === 'copy'}<Spinner />{/if}
				Create
			</Button>
		</div>
	</form>
</Section>

<ConfirmDialog
	bind:open={confirmRename}
	title={up ? `Restart ${vm.name} to rename it?` : `Rename ${vm.name} to ${newName}?`}
	action={up ? 'Apply and restart' : 'Apply'}
	onConfirm={applyGeneral}
>
	{#snippet description()}
		{#if up}
			This VM will be restarted to apply the change. Any open sessions will be closed.
		{/if}
		Old links to <span class="font-mono">{vm.name}</span> stop working, and the ssh user becomes
		<span class="font-mono">{newName}</span>.
	{/snippet}
</ConfirmDialog>

<ConfirmDialog
	bind:open={confirmResources}
	title="Restart {vm.name} to apply?"
	action="Apply and restart"
	onConfirm={applyResources}
>
	{#snippet description()}
		This VM will be restarted to apply the change. Any open sessions will be closed.
	{/snippet}
</ConfirmDialog>

<ConfirmDialog
	bind:open={confirmClone}
	title="Shut down {vm.name} to clone it?"
	action="Create"
	onConfirm={clone}
>
	{#snippet description()}
		This VM will be shut down for the duration of the clone operation.
	{/snippet}
</ConfirmDialog>
