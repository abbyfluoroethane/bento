// Appearance: a palette and a mode. The palette is shadcn's default or
// Catppuccin; Catppuccin in light mode is Latte, in dark mode Mocha.
// mode-watcher keeps both in localStorage and applies them before the
// first paint: the mode as the `dark` class, the palette as `data-theme`.

import { setMode, resetMode, setTheme, theme, userPrefersMode } from 'mode-watcher';

export type Palette = 'default' | 'catppuccin';
export type Mode = 'light' | 'dark' | 'system';

export const palettes: { value: Palette; label: string }[] = [
	{ value: 'default', label: 'Default' },
	{ value: 'catppuccin', label: 'Catppuccin' }
];

export const modes: { value: Mode; label: string }[] = [
	{ value: 'system', label: 'System' },
	{ value: 'light', label: 'Light' },
	{ value: 'dark', label: 'Dark' }
];

export const appearance = {
	get palette(): Palette {
		return theme.current === 'catppuccin' ? 'catppuccin' : 'default';
	},
	set palette(value: Palette) {
		setTheme(value === 'catppuccin' ? 'catppuccin' : '');
	},
	get mode(): Mode {
		return userPrefersMode.current;
	},
	set mode(value: Mode) {
		if (value === 'system') resetMode();
		else setMode(value);
	}
};

/** The name of the theme in effect, for a label. */
export function themeName(dark: boolean): string {
	if (appearance.palette === 'catppuccin') return dark ? 'Catppuccin Mocha' : 'Catppuccin Latte';
	return dark ? 'Dark' : 'Light';
}
