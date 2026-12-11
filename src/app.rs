use laravel::foundation::ApplicationBuilder;
use laravel::{Application, model};

use crate::http::middleware::served_by;
use crate::jobs::ThankSigner;
use crate::models::User;
use crate::routes;

laravel::db::migrations!(fn migrations = "database/migrations");

pub fn configure() -> ApplicationBuilder {
    Application::configure()
        .with_migrations(migrations())
        .with_schema(laravel::db::schema!("database/schema"))
        // Sessions, cache and queues in the PHP app's tables and formats, the PHP
        // app's schedule, and graft:check, which compares these jobs with PHP's.
        .with_providers(|providers| {
            providers.add(graft::Graft::new().job::<ThankSigner>());
        })
        .with_auth(|auth, _| {
            auth.session::<model::Users<User>>();
        })
        .with_routing(|routing, _| {
            routing
                .web(routes::web::routes)
                .channels(routes::channels::routes)
                .routes(routes::php::routes)
                .health("/up");
        })
        .with_middleware(|middleware, _| {
            middleware.append(served_by);
            middleware.web(|web| {
                // Outside EncryptCookies, so it translates the encrypted remember-me cookie.
                web.prepend(graft::remember::remember_cookie);
            });
        })
}

pub fn create() -> Application {
    configure().create()
}
