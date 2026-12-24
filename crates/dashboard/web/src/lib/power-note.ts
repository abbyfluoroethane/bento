// What a VM's stored facts say together that its state badge does not.

export interface PowerFacts {
	state: 'provisioning' | 'starting' | 'running' | 'stopped';
	desired_state: 'running' | 'stopped';
	hardware: 'current' | 'restart-pending';
}

export interface PowerNote {
	text: string;
	/** The action that settles it. */
	action: 'start' | 'restart';
}

export function powerNote(vm: PowerFacts): PowerNote | null {
	if (vm.state === 'running' && vm.hardware === 'restart-pending')
		return { text: 'This VM was resized. It keeps its old size until it restarts.', action: 'restart' };
	// A stop from Bento also changes what is asked for, so this one did not
	// come from Bento.
	if (vm.state === 'stopped' && vm.desired_state === 'running')
		return {
			text: 'This VM is off, but nobody stopped it from Bento. It may have shut itself down.',
			action: 'start'
		};
	return null;
}
