use laravel::auth::{Authenticate, RedirectIfAuthenticated};
use laravel::prelude::*;

use crate::http::handlers::{account, guestbook, login};

// The routes moved from the Laravel PHP app. Every other request falls
// through to it (see php.rs). They share its session, CSRF token, and login.
pub fn routes(route: &mut Router) {
    route.get("/rust/guestbook", guestbook::index);
    route.post("/guestbook", guestbook::store);

    route.middleware(RedirectIfAuthenticated).group(|route| {
        route.post("/login", login::store);
    });

    route.middleware(Authenticate).group(|route| {
        route.get("/rust/account", account::show);
    });
}
