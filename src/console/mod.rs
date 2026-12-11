mod guestbook_stats;
mod inspire;

use std::time::{SystemTime, UNIX_EPOCH};

use laravel::db::{self, col};
use laravel::schedule::{self, Schedule};
use laravel::time::ToSpan;

/// Rust's tasks. Laravel for Rust's scheduler owns cron (`app schedule:run`
/// every minute, or `app schedule:work`); Graft adds the PHP app's own
/// schedule as the task "php schedule", which skips the commands marked
/// #[Ported] to Rust, such as guestbook:stats, so they don't run twice.
#[schedule::tasks]
fn schedule(schedule: &mut Schedule) {
    schedule.command("guestbook:stats").hourly();
    schedule.call(prune_sessions).hourly().name("sessions:prune");
}

/// Deletes sessions idle for a day, and tells the PHP guestbook page, which
/// reads it from the shared cache.
async fn prune_sessions() -> laravel::Result<()> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let deleted = db::table("sessions")
        .filter(col("last_activity").lt(now - 86_400))
        .delete()
        .await?;
    let at = laravel::now().strftime("%Y-%m-%d %H:%M:%S").to_string();
    laravel::cache::put(
        "scheduler:sessions-pruned",
        serde_json::json!({ "at": at, "deleted": deleted }),
        24.hours(),
    )
    .await?;
    Ok(())
}
