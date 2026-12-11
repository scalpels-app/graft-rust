use laravel::model::update;
use laravel::queue::{Queueable, job};

use crate::models::Entry;

/// The Rust port of the PHP app's App\Jobs\ThankSigner. It keeps that class's
/// name and property names, so it runs the jobs the PHP app still dispatches.
#[derive(Queueable)]
pub struct ThankSigner {
    pub entry: Entry,
}

#[job(name = "App\\Jobs\\ThankSigner")]
impl ThankSigner {
    async fn handle(self) -> laravel::Result<()> {
        let mut entry = self.entry;
        update!(entry {
            thanked_at: laravel::now(),
            thanked_by: "rust"
        })
        .await?;
        Ok(())
    }
}
