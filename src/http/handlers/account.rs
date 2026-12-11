use laravel::auth::Auth;
use laravel::prelude::*;
use laravel::view::Html;

use super::{e, page};
use crate::models::User;

/// The logged-in user, read from the session the PHP app shares. Guests go to
/// PHP's login page, and come back here after logging in.
pub async fn show(auth: Auth<User>, session: Session) -> laravel::Result<Html> {
    let user = auth.user().await?.or_abort(401)?;
    let id: String = session.id().chars().take(8).collect();
    Ok(page(
        "Your account",
        &format!(
            "<p>You are logged in as <strong>{}</strong> ({}).</p><p>Session <code>{id}…</code> is the same one the PHP app uses: log out on the <a href=\"/account\">PHP account page</a> and this page logs you out too.</p>",
            e(&user.name),
            e(&user.email),
        ),
    ))
}
