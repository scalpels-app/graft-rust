use laravel::testing::prelude::*;

#[laravel::test]
async fn rust_pages_are_served_by_rust(app: Application) {
    app.get("/rust/guestbook")
        .await
        .assert_ok()
        .assert_see("Guestbook")
        .assert_header("x-served-by", "rust");
}

#[laravel::test]
async fn a_path_can_be_split_between_rust_and_php(app: Application) {
    app.get("/guestbook").await.assert_header("x-served-by", "php-octane");
    app.post("/guestbook").await.assert_header("x-served-by", "rust");
}

#[laravel::test]
async fn other_requests_go_to_the_php_app(app: Application) {
    app.get("/login")
        .await
        .assert_ok()
        .assert_see("Log in")
        .assert_header("x-served-by", "php");
    app.delete("/anything").await.assert_header("x-served-by", "php");
}

#[laravel::test]
async fn guests_are_sent_to_the_php_login_page(app: Application) {
    app.get("/rust/account").await.assert_redirect_to("/login");
}
