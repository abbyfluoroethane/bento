// Where the web terminal stands, as a pure state machine. The component owns
// the socket and the screen; every decision about what to show, which button
// to offer, and when to connect is made here, so it can be tested without a
// browser.
//
//   idle --running or click--> connecting --open--> connected --close--> closed
//    ^                             |                    |                  |
//    |                             +--load failed-------+----> closed --click--> connecting
//    +------------- the VM stopped (connected, closed) ---------------------+

/** Close codes the server sends. */
export const CLOSE = {
	normal: 1000,
	abnormal: 1006,
	accessEnded: 1008,
	failure: 1011,
	notRunning: 4409
} as const;

export type Phase =
	| { at: 'idle' }
	| { at: 'connecting'; starting: boolean }
	| { at: 'connected' }
	| { at: 'closed'; why: string; next: 'start' | 'reconnect' };

export type Event =
	/** The VM started or stopped running. Send it on the change, not per poll. */
	| { type: 'vm'; running: boolean }
	/** The user clicked a connect button. */
	| { type: 'connect'; running: boolean }
	| { type: 'load-failed'; message: string }
	| { type: 'open' }
	| { type: 'close'; code: number; reason: string };

export const idle: Phase = { at: 'idle' };

export function next(phase: Phase, event: Event): Phase {
	switch (event.type) {
		case 'vm':
			// A connection that is starting the VM sees it come up. That is the
			// expected result, not a reason to connect again.
			if (event.running) return phase.at === 'idle' ? { at: 'connecting', starting: false } : phase;
			return phase.at === 'connecting' ? phase : idle;
		case 'connect':
			// The server can know better than the last poll: after it refused
			// because the VM is off, ask it to start the VM.
			return {
				at: 'connecting',
				starting: !event.running || (phase.at === 'closed' && phase.next === 'start')
			};
		case 'load-failed':
			return phase.at === 'connecting'
				? { at: 'closed', why: `Failed to load the terminal: ${event.message}`, next: 'reconnect' }
				: phase;
		case 'open':
			return phase.at === 'connecting' ? { at: 'connected' } : phase;
		case 'close':
			// No automatic reconnect: say why and offer a button.
			return phase.at === 'connecting' || phase.at === 'connected'
				? {
						at: 'closed',
						why: describeClose(event.code, event.reason),
						next: event.code === CLOSE.notRunning ? 'start' : 'reconnect'
					}
				: phase;
	}
}

export function describeClose(code: number, rawReason: string): string {
	const reason = rawReason.trim().replace(/[.\s]+$/, '');
	switch (code) {
		case CLOSE.normal:
			return reason ? `Session ended (${reason}).` : 'Session ended.';
		case CLOSE.notRunning:
			return 'This VM is not running.';
		case CLOSE.accessEnded:
			return 'You no longer have access to this VM.';
		case CLOSE.failure:
			return reason ? `Failed to open a session: ${reason}.` : 'Failed to open a session.';
		case CLOSE.abnormal:
			return 'Connection failed. Make sure you have access to this VM and try again.';
		default:
			return reason || `The connection closed (code ${code}).`;
	}
}

export interface View {
	badge: 'Connected' | 'Connecting' | 'Disconnected';
	note: string;
	button: 'start' | 'reconnect' | null;
}

export function view(phase: Phase, vm: { name: string; state: string }): View {
	switch (phase.at) {
		case 'idle':
			return { badge: 'Disconnected', note: `${vm.name} is ${vm.state}.`, button: 'start' };
		case 'connecting':
			return {
				badge: 'Connecting',
				note: phase.starting ? `Starting ${vm.name}…` : 'Connecting…',
				button: null
			};
		case 'connected':
			return { badge: 'Connected', note: '', button: null };
		case 'closed':
			return { badge: 'Disconnected', note: phase.why, button: phase.next };
	}
}
