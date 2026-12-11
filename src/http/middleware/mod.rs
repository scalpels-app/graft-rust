use laravel::http::{HeaderValue, Next, middleware};
use laravel::prelude::*;

/// Marks which side served a response: `php`, `php-octane` or `php-static`
/// from the PHP app, otherwise `rust`.
#[middleware]
pub async fn served_by(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    if !response.headers().contains_key(graft::php::SERVED_BY) {
        response
            .headers_mut()
            .insert(graft::php::SERVED_BY, HeaderValue::from_static("rust"));
    }
    response
}
