use laravel::console::{Console, command};

use crate::models::Entry;

/// Show how many people signed the guestbook
#[command("guestbook:stats")]
async fn guestbook_stats(console: &mut Console) -> laravel::Result<()> {
    let total = Entry::query().count().await?;
    let thanked = Entry::query().filter(Entry::thanked_at.is_not_null()).count().await?;
    let latest = Entry::query()
        .latest(Entry::id)
        .first()
        .await?
        .map_or_else(|| "none".to_owned(), |entry| entry.name);

    console.line(format!("Entries: {total}"));
    console.line(format!("Thanked: {thanked}"));
    console.line(format!("Latest:  {latest}"));
    console.line(format!("Runtime: Laravel for Rust {}", laravel::VERSION));
    Ok(())
}
