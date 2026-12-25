<script lang="ts">
	import { page } from '$app/state';
	import FileQuestionIcon from 'phosphor-svelte/lib/FileX';
	import * as Empty from '#lib/components/ui/empty/index.js';
	import { Button } from '#lib/components/ui/button/index.js';
</script>

<div class="flex flex-1 items-center justify-center p-6">
	<Empty.Root>
		<Empty.Header>
			<Empty.Media variant="icon"><FileQuestionIcon /></Empty.Media>
			<Empty.Title>{page.status === 404 ? 'Page not found' : 'Something went wrong'}</Empty.Title>
			<Empty.Description>{page.error?.message}</Empty.Description>
		</Empty.Header>
		<Empty.Content>
			<Button href="/">Go to Overview</Button>
		</Empty.Content>
	</Empty.Root>
</div>
