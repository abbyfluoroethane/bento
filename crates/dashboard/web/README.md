# Dashboard app

The Bento dashboard (SPEC 17): SvelteKit, static adapter, shadcn-svelte.
`bentod` embeds the build. Node is needed only to build it.

```
make dashboard          # npm ci when the lockfile changed, then npm run build
make dashboard-check    # svelte-check
make dashboard-dev      # vite on :5173, proxying the API to the dev server
```

Add a component with `npx shadcn-svelte@latest add <name>`; it lands in
`src/lib/components/ui`. Start from a shadcn-svelte block where one fits.
Theme tokens and the Catppuccin themes are in `src/routes/layout.css`.
