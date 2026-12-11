pub mod account;
pub mod guestbook;
pub mod login;

/// Escapes text for HTML.
pub(crate) fn e(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// A page in the same plain style as the PHP app's, so readers see one site.
pub(crate) fn page(title: &str, body: &str) -> laravel::view::Html {
    laravel::view::Html::raw(format!(
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><title>{title}</title>
<style>body{{font-family:system-ui,sans-serif;max-width:40rem;margin:2rem auto;padding:0 1rem;line-height:1.5}}nav a{{margin-right:1rem}}li{{margin:.4rem 0}}.badge{{display:inline-block;padding:.1rem .5rem;border-radius:.4rem;background:#b7410e;color:#fff;font-size:.8rem}}</style></head>
<body><nav><a href="/">Guide</a><a href="/guestbook">PHP guestbook</a><a href="/rust/guestbook">Rust guestbook</a><a href="/rust/account">Rust account</a></nav>
<h1>{title} <span class="badge">served by Laravel for Rust</span></h1>{body}</body></html>"#,
        title = e(title),
    ))
}
