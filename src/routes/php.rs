use laravel::http::middleware::{LimitBody, LimitUploads};
use laravel::prelude::*;

use graft::php;

/// The Laravel PHP app answers every request the Rust routes don't match.
///
/// These routes have no middleware group, so PHP gets the request as the
/// browser sent it and runs its own sessions, cookies, and CSRF protection. A
/// wildcard is the least specific route, so any route in web.rs that matches
/// a request wins over it.
///
/// A path that Rust claims for some methods answers the others with `405`, not
/// with PHP. When Rust takes over one method of a PHP path, such as `POST
/// /guestbook`, register PHP here for the methods that path still needs.
pub fn routes(route: &mut Router) {
    // PHP enforces its own limits (post_max_size, upload_max_filesize).
    route
        .middleware(LimitBody::none())
        .middleware(LimitUploads::none())
        .group(|route| {
            // Octane opt-in: routes known to be safe under Laravel Octane run in its
            // workers, which keep the app booted between requests. Add a route here
            // once its code passes in Octane; remove it to roll back.
            route.get("/guestbook", php::octane);
            route.get("/runtime", php::octane);

            // Paths whose POST moved to Rust (web.rs) keep their pages in PHP.
            route.get("/login", login_page);

            route.any("/", php::classic);
            route.any("/{*path}", php::classic);
        });
}

/// PHP's login page, marked so `Authenticate` sends guests of Rust pages there.
#[laravel::auth::page(login)]
pub async fn login_page(request: php::Request) -> php::Response {
    php::classic(request).await
}
