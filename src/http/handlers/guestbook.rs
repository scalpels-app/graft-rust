use laravel::model::create;
use laravel::prelude::*;
use laravel::time::ToSpan;
use laravel::view::Html;

use super::{e, page};
use crate::jobs::ThankSigner;
use crate::models::Entry;

/// The guestbook, read by Rust from the PHP app's table and session.
pub async fn index(session: Session) -> laravel::Result<Html> {
    let entries = Entry::query().latest(Entry::id).limit(20).get().await?;
    let name: Option<String> = session.get("name");
    // Shared with the PHP page, through the PHP app's cache table or Redis...
    let total = laravel::cache::increment_or_add("guestbook:views", 1, 24.hours()).await?;
    let heartbeat: Option<String> = laravel::cache::get("scheduler:classic-heartbeat").await?;
    let mut list = String::new();
    for entry in &entries {
        let thanked = match &entry.thanked_by {
            Some(by) => format!(" <small>(thanked by {})</small>", e(by)),
            None => String::new(),
        };
        list.push_str(&format!(
            "<li><strong>{}</strong>: {}{thanked}</li>",
            e(&entry.name),
            e(&entry.message)
        ));
    }
    let greeting = name.map_or_else(String::new, |name| {
        format!("<p>The shared session knows you as {}.</p>", e(&name))
    });
    Ok(page(
        "Guestbook",
        &format!(
            "{greeting}<p>Both apps have shown the guestbook {total} times today (a counter in the shared cache). PHP's scheduler last ran at {}.</p><p><a href=\"/guestbook\">Sign it on the PHP page</a>; the form posts to Rust.</p><ul>{list}</ul>",
            e(heartbeat.as_deref().unwrap_or("never")),
        ),
    ))
}

#[laravel::input(fills = Entry)]
#[validate(anyone)]
pub struct NewEntry {
    #[validate(required, max_length(255))]
    name: String,
    #[validate(required, max_length(500))]
    message: String,
}

/// Ported from the PHP app's GuestbookController@store. The PHP app still shows
/// the guestbook, and reads the name and status this puts in the shared session.
pub async fn store(session: Session, Valid(form): Valid<NewEntry>) -> laravel::Result<Redirect> {
    let entry = create!(Entry { ..form }).await?;
    session.put("name", &entry.name);
    ThankSigner { entry: entry.clone() }.dispatch().await?;

    Ok(Redirect::to("/guestbook").with(
        "status",
        format!("Thanks for signing, {}! (saved by Laravel for Rust)", entry.name),
    ))
}
