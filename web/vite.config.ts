import tailwindcss from '@tailwindcss/vite';
import adapter from '@sveltejs/adapter-static';
import { sveltekit } from '@sveltejs/kit/vite';
import { defineConfig } from 'vite';

// `npm run dev` proxies the API and the terminal socket to a simulated
// fleet: `make dev-server`.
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
			// index.html.
			adapter: adapter({ fallback: 'index.html' })
		})
	],
	build: {
		// ghostty-web inlines its WebAssembly parser. Its chunk is
		// large and loads only on the Terminal tab.
		chunkSizeWarningLimit: 900,
		rolldownOptions: {
			output: {
				// Every page shares most of the code, so ship it as one chunk rather
				// than dozens of small requests. ghostty-web stays out so it loads
				// lazily, and SvelteKit's entry shim must stay its own module so it
				// can find the client runtime.
				codeSplitting: {
					groups: [
						{
							name: 'app',
							test: (id) => !/ghostty-web|[\\/]runtime[\\/]client[\\/]entry\.js/.test(id)
						}
					]
				}
			}
		}
	},
	server: {
		proxy: {
			'/api': backend,
			'/logout': backend,
			'^/vm/[^/]+/terminal/ws': { target: backend, ws: true }
		}
	}
});
