use laravel::auth::Auth;
use laravel::hash::Password;
use laravel::prelude::*;

use crate::models::User;

#[laravel::input]
#[validate(anyone)]
pub struct Login {
    #[validate(required, email)]
    email: String,
    #[validate(required)]
    password: Password,
    #[serde(default)]
    remember: Option<String>,
}

/// Ported from the PHP app's LoginController@store. The login lands in the
/// shared session, so the PHP app's pages see the user as logged in.
pub async fn store(auth: Auth<User>, session: Session, Valid(form): Valid<Login>) -> laravel::Result<Redirect> {
    auth.attempt(&form.email, &form.password)
        .remember(form.remember.is_some())
        .await?;

    // The page PHP's auth middleware remembered for this guest, if any.
    let intended = session
        .pull::<String>("url.intended")
        .unwrap_or_else(|| "/account".into());
    Ok(Redirect::to(intended))
}
