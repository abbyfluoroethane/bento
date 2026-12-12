//! The HTML the control plane writes itself.
//!
//! The sign-in landing page and the SSH key-linking page. They are reached
//! without a session, so they carry their own styling instead of relying on
//! the dashboard assets.

pub(crate) fn escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            other => escaped.push(other),
        }
    }
    escaped
}

/// The dashboard's fonts and color tokens, for the pages served before
/// sign-in (SPEC 17.2, 17.3). The values are the dashboard's: the neutral
/// theme, light and dark, and Catppuccin Latte and Mocha. They are copied
/// here because these pages cannot load the app's stylesheet.
///
/// Without script the page follows the operating system. [`THEME_SCRIPT`]
/// then applies the theme the visitor chose in the dashboard, which the
/// dashboard keeps in `localStorage`.
const THEME_CSS: &str = r#"
@font-face { font-family: "IBM Plex Sans"; font-weight: 400; font-display: swap; src: url("/assets/fonts/ibm-plex-sans-latin-400-normal.woff2") format("woff2"); }
@font-face { font-family: "IBM Plex Sans"; font-weight: 500; font-display: swap; src: url("/assets/fonts/ibm-plex-sans-latin-500-normal.woff2") format("woff2"); }
@font-face { font-family: "IBM Plex Sans"; font-weight: 600; font-display: swap; src: url("/assets/fonts/ibm-plex-sans-latin-600-normal.woff2") format("woff2"); }
@font-face { font-family: "IBM Plex Mono"; font-weight: 400; font-display: swap; src: url("/assets/fonts/ibm-plex-mono-latin-400-normal.woff2") format("woff2"); }
:root { color-scheme: light; --background: #ffffff; --foreground: #0a0a0a; --muted: #737373; --border: #e5e5e5; --panel: #fafafa; --card: #ffffff; --primary: #171717; --primary-foreground: #fafafa; }
:root.dark { color-scheme: dark; --background: #0a0a0a; --foreground: #fafafa; --muted: #a1a1a1; --border: #262626; --panel: #0a0a0a; --card: #171717; --primary: #e5e5e5; --primary-foreground: #171717; }
:root[data-theme="catppuccin"] { --background: #eff1f5; --foreground: #4c4f69; --muted: #5c5f77; --border: #bcc0cc; --panel: #e6e9ef; --card: #eff1f5; --primary: #1e66f5; --primary-foreground: #eff1f5; }
:root[data-theme="catppuccin"].dark { --background: #1e1e2e; --foreground: #cdd6f4; --muted: #bac2de; --border: #45475a; --panel: #181825; --card: #1e1e2e; --primary: #89b4fa; --primary-foreground: #1e1e2e; }
@media (prefers-color-scheme: dark) {
  :root:not(.light) { color-scheme: dark; --background: #0a0a0a; --foreground: #fafafa; --muted: #a1a1a1; --border: #262626; --panel: #0a0a0a; --card: #171717; --primary: #e5e5e5; --primary-foreground: #171717; }
  :root[data-theme="catppuccin"]:not(.light) { --background: #1e1e2e; --foreground: #cdd6f4; --muted: #bac2de; --border: #45475a; --panel: #181825; --card: #1e1e2e; --primary: #89b4fa; --primary-foreground: #1e1e2e; }
}
* { box-sizing: border-box; }
html, body { min-height: 100%; margin: 0; }
body { background: var(--background); color: var(--foreground); font: 400 14px/1.5 "IBM Plex Sans", ui-sans-serif, system-ui, sans-serif; }
code, .mono { font-family: "IBM Plex Mono", ui-monospace, monospace; }
.btn { display: inline-flex; align-items: center; justify-content: center; height: 2.25rem; padding: 0 1rem; border: 0; background: var(--primary); color: var(--primary-foreground); font: inherit; font-weight: 500; text-decoration: none; cursor: pointer; }
.btn:hover { opacity: 0.9; }
.btn:focus-visible { outline: 2px solid var(--foreground); outline-offset: 2px; }
"#;

/// Applies the dashboard's saved mode and theme (the keys `mode-watcher`
/// writes). It runs before the body paints. With script off, or nothing
/// saved, the CSS above follows the operating system.
const THEME_SCRIPT: &str = r#"<script>
try {
  var mode = localStorage.getItem("mode-watcher-mode");
  var theme = localStorage.getItem("mode-watcher-theme");
  var root = document.documentElement;
  if (mode === "dark" || mode === "light") root.classList.add(mode);
  if (theme) root.setAttribute("data-theme", theme);
} catch (e) {}
</script>"#;

/// The shared frame for the small pages: one bordered panel in the middle.
/// It carries no script at all, because the key-linking page shows values a
/// client chose; it follows the operating system's light or dark setting.
pub(crate) fn page(title: &str, body: &str) -> String {
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="robots" content="noindex">
<title>{title} &middot; bento</title>
<link rel="icon" type="image/svg+xml" href="/assets/branding/favicon.svg">
<style>{THEME_CSS}
body {{ min-height: 100vh; display: flex; align-items: center; justify-content: center; padding: 1.5rem; background: var(--panel); }}
main {{ width: 100%; max-width: 30rem; background: var(--card); border: 1px solid var(--border); padding: 1.5rem; }}
h1 {{ font-size: 1.125rem; font-weight: 600; margin: 0 0 0.75rem; }}
p {{ margin: 0 0 1rem; }}
dl {{ margin: 0 0 1.5rem; }}
dt {{ font-size: 0.75rem; color: var(--muted); margin-top: 0.875rem; }}
dd {{ margin: 0.125rem 0 0; font-family: "IBM Plex Mono", ui-monospace, monospace; font-size: 0.8125rem; overflow-wrap: anywhere; }}
.muted {{ color: var(--muted); font-size: 0.8125rem; }}
button, .button {{ display: inline-flex; align-items: center; height: 2.25rem; padding: 0 1rem; border: 0; font: inherit; font-weight: 500;
          text-decoration: none; background: var(--primary); color: var(--primary-foreground); cursor: pointer; }}
.actions {{ display: flex; align-items: center; gap: 1rem; }}
a {{ color: inherit; }}
a.button {{ color: var(--primary-foreground); }}
code {{ font-size: 0.9em; }}
</style>
</head>
<body><main>
{body}
</main></body>
</html>
"#
    )
}

/// The sign-in page as a browser sees it, for previews outside the gate.
pub fn sign_in_page(provider_name: Option<&str>) -> String {
    let label = match provider_name {
        Some(name) if !name.is_empty() => format!("Sign in with {}", escape(name)),
        _ => "Sign in".to_string(),
    };
    splash(&label)
}

/// The release's codename, shown beside the version on the sign-in page.
pub const CODENAME: &str = "Katsu";

/// The sign-in page: the wordmark and the sign-in button in the middle of
/// the page, and the version line at the bottom. Fonts, colors, and square
/// corners are the dashboard's ([`THEME_CSS`]). The page works without
/// script.
pub(crate) fn splash(button_label: &str) -> String {
    let version = env!("CARGO_PKG_VERSION");
    let codename = CODENAME;
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="robots" content="noindex">
<title>Sign in &middot; bento</title>
<link rel="icon" type="image/svg+xml" href="/assets/branding/favicon.svg">
<link rel="alternate icon" type="image/png" href="/assets/branding/favicon.png">
{THEME_SCRIPT}
<style>{THEME_CSS}
body {{ min-height: 100vh; display: grid; grid-template-rows: 1fr auto; }}
main {{ display: flex; flex-direction: column; align-items: center; justify-content: center; gap: 2rem; padding: 1.5rem; }}
.wordmark {{ display: block; width: 12rem; aspect-ratio: 722 / 136; background: var(--foreground);
            -webkit-mask: url("/assets/branding/wordmark.png") no-repeat center / contain; mask: url("/assets/branding/wordmark.png") no-repeat center / contain; }}
main .btn {{ width: min(100%, 20rem); height: 2.5rem; }}
footer {{ padding: 1rem 1.5rem; text-align: center; font-size: 0.75rem; color: var(--muted); }}
footer a {{ color: inherit; }}
footer a:hover {{ color: var(--foreground); }}
</style>
</head>
<body>
<main>
<span class="wordmark" role="img" aria-label="bento"></span>
<a class="btn" href="/login">{button_label}</a>
</main>
<footer>v{version} &ldquo;{codename}&rdquo; &middot; Made with love by the bento team &lt;3 &middot; <a href="https://github.com/abbyfluoroethane/bento/blob/main/LICENSE">MIT License</a></footer>
</body>
</html>
"#
    )
}
