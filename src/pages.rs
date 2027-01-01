//! The few pages Bento writes itself: signing in, linking an SSH key, and
//! what the proxy says when it has no VM to show. They carry their own styles,
//! because a visitor sees them without a session or on another domain.

use crate::node::escape;
use crate::store::Pairing;
use crate::types::{State, User, Vm};

/// The release's codename, shown beside the version on the sign-in page.
const CODENAME: &str = "Katsu";

/// The dashboard's fonts and color tokens. Without script the page follows
/// the operating system.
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

/// Applies the mode and theme the visitor chose in the dashboard.
const THEME_SCRIPT: &str = r#"<script>
try {
  var mode = localStorage.getItem("mode-watcher-mode");
  var theme = localStorage.getItem("mode-watcher-theme");
  var root = document.documentElement;
  if (mode === "dark" || mode === "light") root.classList.add(mode);
  if (theme) root.setAttribute("data-theme", theme);
} catch (e) {}
</script>"#;

/// The frame of every page. `head` goes between the viewport and the styles.
fn shell(head: &str, style: &str, body: &str) -> String {
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
{head}<style>{style}</style>
</head>
<body>
{body}
</body>
</html>
"#
    )
}

/// What the pages on the dashboard's domain add to the head.
const DASHBOARD_ICON: &str =
    r#"<link rel="icon" type="image/svg+xml" href="/assets/branding/favicon.svg">"#;

/// One bordered panel in the middle. It has no script, because the linking
/// page shows values a client chose.
fn page(title: &str, body: &str) -> String {
    let head = format!(
        r#"<meta name="robots" content="noindex">
<title>{title} &middot; bento</title>
{DASHBOARD_ICON}
"#
    );
    let style = format!(
        r#"{THEME_CSS}
body {{ min-height: 100vh; display: flex; align-items: center; justify-content: center; padding: 1.5rem; background: var(--panel); }}
main {{ width: 100%; max-width: 30rem; background: var(--card); border: 1px solid var(--border); padding: 1.5rem; }}
h1 {{ font-size: 1.125rem; font-weight: 600; margin: 0 0 0.75rem; }}
p {{ margin: 0 0 1rem; }} dl {{ margin: 0 0 1.5rem; }}
dt {{ font-size: 0.75rem; color: var(--muted); margin-top: 0.875rem; }}
dd {{ margin: 0.125rem 0 0; font-family: "IBM Plex Mono", ui-monospace, monospace; font-size: 0.8125rem; overflow-wrap: anywhere; }}
.muted {{ color: var(--muted); font-size: 0.8125rem; }}
button, .button {{ display: inline-flex; align-items: center; height: 2.25rem; padding: 0 1rem; border: 0; font: inherit; font-weight: 500; text-decoration: none; background: var(--primary); color: var(--primary-foreground); cursor: pointer; }}
.actions {{ display: flex; align-items: center; gap: 1rem; }}
a {{ color: inherit; }} a.button {{ color: var(--primary-foreground); }} code {{ font-size: 0.9em; }}
"#
    );
    shell(&head, &style, &format!("<main>\n{body}\n</main>"))
}

/// The wordmark and one button.
pub fn sign_in(provider: &str) -> String {
    let button_label = match provider {
        "" => "Sign in".to_owned(),
        name => format!("Sign in with {}", escape(name)),
    };
    let version = env!("CARGO_PKG_VERSION");
    let head = format!(
        r#"<meta name="robots" content="noindex">
<title>Sign in &middot; bento</title>
{DASHBOARD_ICON}
<link rel="alternate icon" type="image/png" href="/assets/branding/favicon.png">
{THEME_SCRIPT}
"#
    );
    let style = format!(
        r#"{THEME_CSS}
body {{ min-height: 100vh; display: grid; grid-template-rows: 1fr auto; }}
main {{ display: flex; flex-direction: column; align-items: center; justify-content: center; gap: 2rem; padding: 1.5rem; }}
.wordmark {{ display: block; width: 12rem; aspect-ratio: 722 / 136; background: var(--foreground); -webkit-mask: url("/assets/branding/wordmark.png") no-repeat center / contain; mask: url("/assets/branding/wordmark.png") no-repeat center / contain; }}
main .btn {{ width: min(100%, 20rem); height: 2.5rem; }}
footer {{ padding: 1rem 1.5rem; text-align: center; font-size: 0.75rem; color: var(--muted); }}
footer a {{ color: inherit; }} footer a:hover {{ color: var(--foreground); }}
"#
    );
    let body = format!(
        r#"<main>
<span class="wordmark" role="img" aria-label="bento"></span>
<a class="btn" href="/login">{button_label}</a>
</main>
<footer>v{version} &ldquo;{CODENAME}&rdquo; &middot; Made with love by the bento team &lt;3 &middot; <a href="https://github.com/abbyfluoroethane/bento/blob/main/LICENSE">MIT License</a></footer>"#
    );
    shell(&head, &style, &body)
}

pub fn confirm_link(token: &str, pairing: &Pairing, user: &User) -> String {
    let comment = match &*pairing.comment {
        "" => String::new(),
        comment => format!("<dt>Comment</dt><dd>{}</dd>", escape(comment)),
    };
    let body = format!(
        r#"<h1>Link this SSH key?</h1>
<p>Signing in over SSH with this key will give it the access of
<strong>{name}</strong>.</p>
<p class="muted">Check the fingerprint against the one your terminal printed.
If they differ, or you did not just run <code>ssh</code>, close this page.</p>
<dl>
<dt>Account</dt><dd>{name}</dd>
<dt>Fingerprint</dt><dd>{fingerprint}</dd>
{comment}
</dl>
<form method="post" action="/link/{token}" class="actions">
<button type="submit">Link this key</button>
<span class="muted">or <a href="/">cancel</a></span>
</form>"#,
        name = escape(&user.name),
        fingerprint = escape(&pairing.fingerprint),
        token = escape(token),
    );
    page("Link an SSH key", &body)
}

pub fn linked(pairing: &Pairing, user: &User) -> String {
    let body = format!(
        r#"<h1>Key linked</h1>
<p>This key now signs in as <strong>{name}</strong>.</p>
<dl><dt>Fingerprint</dt><dd>{fingerprint}</dd></dl>
<p class="muted">The terminal you started from should say so too. Open the
<a href="/">dashboard</a>, or run <code>ssh</code> again for the command line.</p>"#,
        name = escape(&user.name),
        fingerprint = escape(&pairing.fingerprint),
    );
    page("SSH key linked", &body)
}

pub fn dead_link(reason: &str) -> String {
    let body = format!(
        r#"<h1>This link cannot be used</h1>
<p>{}</p>
<p class="muted">Links last a few minutes and work once. Connect with
<code>ssh</code> again to get a fresh one.</p>"#,
        escape(reason),
    );
    page("Link not usable", &body)
}

/// The proxy's styles. They match the dashboard's Catppuccin theme.
const PROXY_CSS: &str = r#":root { --base: #eff1f5; --mantle: #e6e9ef; --surface: #ccd0da; --text: #4c4f69; --subtext: #6c6f85; --mauve: #8839ef; --green: #40a02b; --yellow: #df8e1d; --red: #d20f39; --overlay1: #8c8fa1; }
@media (prefers-color-scheme: dark) {
  :root { --base: #1e1e2e; --mantle: #181825; --surface: #313244; --text: #cdd6f4; --subtext: #a6adc8; --mauve: #cba6f7; --green: #a6e3a1; --yellow: #f9e2af; --red: #f38ba8; --overlay1: #7f849c; }
}
* { margin: 0; padding: 0; box-sizing: border-box; }
body { background: var(--base); color: var(--text); font-family: "IBM Plex Sans", ui-sans-serif, system-ui, sans-serif; min-height: 100vh; display: flex; align-items: center; justify-content: center; padding: 2rem; }
main { background: var(--mantle); border: 1px solid var(--surface); border-radius: 8px; padding: 2.5rem 3rem; max-width: 34rem; }
.code { font-family: "IBM Plex Mono", ui-monospace, monospace; color: var(--mauve); font-size: 0.9rem; letter-spacing: 0.1em; }
h1 { font-family: "IBM Plex Mono", ui-monospace, monospace; font-size: 1.4rem; font-weight: 600; margin: 0.4rem 0 1rem; }
p { margin: 0.5rem 0; line-height: 1.5; }
code, .state { font-family: "IBM Plex Mono", ui-monospace, monospace; }
.state { display: inline-flex; align-items: center; gap: 0.5em; margin-top: 0.75rem; padding: 0.3em 0.8em; border: 1px solid var(--overlay1); border-left: 4px solid var(--overlay1); border-radius: 4px; }
.state .dot { width: 0.6em; height: 0.6em; border-radius: 50%; background: var(--overlay1); }
.state.running { border-color: var(--green); } .state.running .dot { background: var(--green); }
.state.starting { border-color: var(--yellow); } .state.starting .dot { background: var(--yellow); }
.state.stopped { border-color: var(--overlay1); } .state.stopped .dot { background: var(--overlay1); }
.state.error { border-color: var(--red); } .state.error .dot { background: var(--red); }
.hint { color: var(--subtext); font-size: 0.85rem; margin-top: 1.25rem; }"#;

fn proxy_page(code: u16, head: &str, body: &str) -> String {
    let head = format!("{head}<title>{code} · bento</title>\n");
    shell(&head, PROXY_CSS, &format!("<main>\n<p class=\"code\">{code}</p>\n{body}\n</main>"))
}

/// The same for a name that is free, one that is private to someone else, and
/// one whose website is off, so that nobody can tell them apart.
pub fn nothing_here() -> String {
    proxy_page(404, "", "<h1>nothing here</h1>\n<p>This name does not point to anything.</p>")
}

pub fn unavailable(vm: &Vm) -> String {
    let class = if vm.state == State::Provisioning { State::Starting } else { vm.state };
    let body = format!(
        r#"<h1>instance unavailable</h1>
<p>The instance <code>{name}</code> is not ready.</p>
<p class="state {class}"><span class="dot"></span>{state}</p>
<p class="hint">This page refreshes every 5 seconds.</p>"#,
        name = escape(&vm.name),
        state = vm.state,
    );
    proxy_page(503, "<meta http-equiv=\"refresh\" content=\"5\">\n", &body)
}
