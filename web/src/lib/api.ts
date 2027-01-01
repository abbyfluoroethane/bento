// The JSON API. Every call sends the session cookie. A state
// change sends `Content-Type: application/json`, which a
// cross-site form cannot.

export type State = 'provisioning' | 'starting' | 'running' | 'stopped';
export type Visibility = 'off' | 'private' | 'public';
export type Arch = 'x86_64' | 'aarch64';
/** What a share grants. Each level includes the ones before it. */
export type Access = 'visit' | 'connect' | 'manage';

export interface Usage {
	instances: number;
	vcpu: number;
	memory_mib: number;
	disk_gib: number;
}

export interface Whoami {
	user: { id: number; name: string; email: string; created_at: string };
	usage: Usage;
	operator: boolean;
	db_path?: string;
	base_domain: string;
	instance_domain: string;
}

export interface Instance {
	uuid: string;
	name: string;
	owner: string;
	/** The name of the machine that holds it. */
	node: string;
	state: State;
	desired_state: 'running' | 'stopped';
	/** `restart-pending`: it runs with an old size until a restart. */
	hardware: 'current' | 'restart-pending';
	address: string;
	mac: string;
	image: string;
	arch: Arch;
	base_checksum: string;
	vcpu: number;
	memory_mib: number;
	disk_gib: number;
	nested: boolean;
	ksm: boolean;
	http_port: number;
	visibility: Visibility;
	created_at: string;
	last_seen_at: string;
	shared_with_me: boolean;
	/** What the viewer may do. A listed VM is at least `connect`. */
	access: 'owner' | 'manage' | 'connect';
}

export interface Series {
	at: number[];
	value: number[];
}

export interface Machine {
	host_id: number;
	name: string;
	cpu_count: number;
	memory_total_mib: number;
	storage_total_gib: number;
	storage_used_gib: number;
	provisioned: Usage;
	cpu_pct: Series;
	memory_used_mib: Series;
	placeholder: boolean;
}

export interface InstanceMetrics {
	cpu_pct: Series;
	memory_used_mib: Series;
	memory_total_mib: number;
	storage_used_gib: number;
	placeholder: boolean;
}

export interface Share {
	user: string;
	level: Access;
	created_at: string;
}

export interface Shares {
	/** The level every account holds, or null when not shared with everyone. */
	everyone: Access | null;
	users: Share[];
}

export interface ImageStatus {
	name: string;
	retired: boolean;
	arches: {
		arch: Arch;
		url: string;
		pinned: string | null;
		holders: { host: string; checksum: string }[];
		older_instances: number;
	}[];
}

export interface Defaults {
	vcpu: number;
	memory_mib: number;
	disk_gib: number;
}

export interface CreateOptions {
	images: string[];
	arches: Arch[];
	defaults: Defaults & { image: string | null };
	reserved_names: string[];
}

export interface SshKey {
	id: number;
	fingerprint: string;
	comment: string;
	public_key: string;
	created_at: string;
}

/** Whether the MCP connector is on, and the URL an app connects to. */
export interface McpStatus {
	enabled: boolean;
	url: string | null;
}

/** An app asking to act as you. The app chose its own name. */
export interface McpRequest {
	client_name: string | null;
	client_id: string;
	/** Where you are sent after you answer. The app cannot choose this freely. */
	redirect_host: string;
	user: string;
}

/** An app you have connected. */
export interface McpApp {
	client_id: string;
	name: string | null;
	redirect_host: string | null;
	/** Seconds since 1970. */
	connected_at: number;
}

export interface UserRow {
	name: string;
	email: string;
	operator: boolean;
	provisioned: Usage;
	cpu_pct: number;
	memory_used_mib: number;
	storage_used_gib: number;
	placeholder: boolean;
}

export interface Setting {
	section: string;
	key: string;
	value: string;
}

export interface Config {
	base_domain: string;
	instance_domain: string;
	db_path: string;
	defaults: Defaults;
	reserved_names: string[];
	operators: string[];
	settings: Setting[];
}

/** A refusal from the API: the status and the message `error_parts` chose. */
export class ApiError extends Error {
	constructor(
		readonly status: number,
		message: string
	) {
		super(message);
	}
}

async function call<T>(method: string, path: string, body?: unknown, signal?: AbortSignal): Promise<T> {
	const init: RequestInit = { method, credentials: 'same-origin', headers: {}, signal };
	if (body !== undefined) {
		init.body = JSON.stringify(body);
		(init.headers as Record<string, string>)['Content-Type'] = 'application/json';
	}
	let response: Response;
	try {
		response = await fetch(path, init);
	} catch {
		throw new ApiError(0, "Can't reach Bento. Check your connection.");
	}
	if (response.status === 401) {
		// The session ended. A page load reaches the sign-in gate.
		location.reload();
		throw new ApiError(401, 'Your session has expired. Please sign in again.');
	}
	if (response.status === 204) return undefined as T;
	const text = await response.text();
	let data: unknown = undefined;
	try {
		data = text ? JSON.parse(text) : undefined;
	} catch {
		// A proxy in front of Bento can answer with HTML.
	}
	if (!response.ok) {
		const message =
			(data as { error?: string } | undefined)?.error ?? `${response.status} ${response.statusText}`;
		throw new ApiError(response.status, message);
	}
	return data as T;
}

const enc = encodeURIComponent;

export const api = {
	whoami: (signal?: AbortSignal) => call<Whoami>('GET', '/api/whoami', undefined, signal),

	instances: (signal?: AbortSignal) =>
		call<{ instances: Instance[]; usage: Usage }>('GET', '/api/instances', undefined, signal),
	instance: (uuid: string, signal?: AbortSignal) =>
		call<Instance>('GET', `/api/instances/${enc(uuid)}`, undefined, signal),
	create: (spec: {
		name: string;
		image: string;
		arch?: Arch;
		vcpu: number;
		memory_mib: number;
		disk_gib: number;
		nested: boolean;
		ksm: boolean;
	}) => call<Instance>('POST', '/api/instances', spec),
	remove: (uuid: string) => call<void>('DELETE', `/api/instances/${enc(uuid)}`),
	action: (uuid: string, action: 'start' | 'stop' | 'restart') =>
		call<{ action: string; uuid: string }>('POST', `/api/instances/${enc(uuid)}/${action}`),
	rename: (uuid: string, newName: string) =>
		call<Instance>('POST', `/api/instances/${enc(uuid)}/rename`, { new_name: newName }),
	copy: (uuid: string, name: string, diskGib?: number) =>
		call<Instance>('POST', `/api/instances/${enc(uuid)}/copy`, {
			name,
			disk_gib: diskGib ?? 0
		}),
	/** `restart` stops a running VM for the change and starts it again. */
	resize: (uuid: string, spec: Partial<Defaults> & { nested?: boolean; restart?: boolean }) =>
		call<Instance>('POST', `/api/instances/${enc(uuid)}/resize`, spec),
	setPort: (uuid: string, port: number) =>
		call<Instance>('POST', `/api/instances/${enc(uuid)}/port`, { port }),
	setVisibility: (uuid: string, visibility: Visibility) =>
		call<Instance>('POST', `/api/instances/${enc(uuid)}/visibility`, { visibility }),
	metrics: (uuid: string, windowSeconds: number, signal?: AbortSignal) =>
		call<InstanceMetrics>(
			'GET',
			`/api/instances/${enc(uuid)}/metrics?window=${windowSeconds}`,
			undefined,
			signal
		),

	shares: (uuid: string) => call<Shares>('GET', `/api/instances/${enc(uuid)}/shares`),
	/** Shares with a user, or changes the level of the share they have. */
	addShare: (uuid: string, user: string, level: Access) =>
		call<Share>('POST', `/api/instances/${enc(uuid)}/shares`, { user, level }),
	setEveryone: (uuid: string, level: Access | null) =>
		call<{ level: Access | null }>('PUT', `/api/instances/${enc(uuid)}/everyone`, { level }),
	userNames: () => call<string[]>('GET', '/api/user-names'),
	removeShare: (uuid: string, user: string) =>
		call<void>('DELETE', `/api/instances/${enc(uuid)}/shares/${enc(user)}`),

	images: (signal?: AbortSignal) => call<ImageStatus[]>('GET', '/api/images', undefined, signal),
	createOptions: () => call<CreateOptions>('GET', '/api/create-options'),
	machines: (windowSeconds: number, signal?: AbortSignal) =>
		call<Machine[]>('GET', `/api/machines?window=${windowSeconds}`, undefined, signal),

	sshKeys: () => call<SshKey[]>('GET', '/api/ssh-keys'),
	addSshKey: (publicKey: string, comment: string) =>
		call<SshKey>('POST', '/api/ssh-keys', { public_key: publicKey, comment }),
	removeSshKey: (id: number) => call<void>('DELETE', `/api/ssh-keys/${id}`),

	mcpStatus: () => call<McpStatus>('GET', '/api/mcp/status'),
	mcpRequest: (id: string) => call<McpRequest>('GET', `/api/mcp/requests/${enc(id)}`),
	answerMcpRequest: (id: string, approve: boolean) =>
		call<{ redirect: string }>('POST', `/api/mcp/requests/${enc(id)}`, { approve }),
	mcpApps: () => call<{ apps: McpApp[] }>('GET', '/api/mcp/apps'),
	disconnectMcpApp: (clientId: string) => call<void>('DELETE', `/api/mcp/apps/${enc(clientId)}`),

	users: (signal?: AbortSignal) => call<UserRow[]>('GET', '/api/users', undefined, signal),
	config: () => call<Config>('GET', '/api/config')
};

/** Ends the session. The server answers with a redirect. */
export async function signOut() {
	await fetch('/logout', { method: 'POST', credentials: 'same-origin' }).catch(() => {});
	location.assign('/');
}

/** The message to show for a failed call. */
export function message(error: unknown): string {
	if (error instanceof Error) return error.message;
	return String(error);
}
