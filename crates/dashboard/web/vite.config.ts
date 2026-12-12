import tailwindcss from '@tailwindcss/vite';
import adapter from '@sveltejs/adapter-static';
import { sveltekit } from '@sveltejs/kit/vite';
import { defineConfig } from 'vite';

// `npm run dev` proxies the API and the terminal socket to the dashboard
// dev server over the test fakes:
// BENTO_DEV_PORT=18080 cargo test -p bento-api dev_server -- --nocapture
const backend = `http://127.0.0.1:${process.env.BENTO_DEV_PORT ?? '18080'}`;

export default defineConfig({
	plugins: [
		tailwindcss(),
		sveltekit({
			compilerOptions: {
				// Force runes mode for the project, except for libraries. Can be removed in svelte 6.
				runes: ({ filename }) =>
					filename.split(/[/\\]/).includes('node_modules') ? undefined : true
			},
			// A single-page app: `serve` answers every dashboard path with
			// index.html (SPEC 17.1).
			adapter: adapter({ fallback: 'index.html' })
		})
	],
	build: {
		// ghostty-web inlines its WebAssembly parser (SPEC 17.6). Its chunk is
		// large and loads only on the Terminal tab.
		chunkSizeWarningLimit: 700
	},
	server: {
		proxy: {
			'/api': backend,
			'/logout': backend,
			'^/vm/[^/]+/terminal/ws': { target: backend, ws: true }
		}
	}
});
