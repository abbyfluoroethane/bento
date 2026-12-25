// One confirmation dialog for the whole app. An action that changes a VM's
// power state asks through here before it runs, wherever it was started
// from: the Danger zone, a row menu, or the terminal.

export interface Question {
	title: string;
	body: string;
	action: string;
	destructive?: boolean;
	run: () => Promise<unknown>;
}

class Confirm {
	question = $state<Question | null>(null);

	ask(question: Question) {
		this.question = question;
	}
}

export const confirm = new Confirm();
