//! Registration is off unless `settings.auth.allow_registration` is true.

use loco_admin::app::App;
use loco_rs::{
    app::Hooks, boot::StartMode, environment::Environment, testing::prelude::*, TestServer,
};
use serde_json::json;
use serial_test::serial;
use std::net::SocketAddr;

use super::prepare_data;

/// Boot the test app with `settings.auth` removed, i.e. the default config.
async fn default_server() -> (TestServer, loco_rs::app::AppContext) {
    let mut config = App::load_config(&Environment::Test).await.unwrap();
    if let Some(serde_json::Value::Object(settings)) = config.settings.as_mut() {
        settings.remove("auth");
    }
    let boot = App::boot(StartMode::ServerOnly, &Environment::Test, config)
        .await
        .unwrap();
    let server = TestServer::new(
        boot.router
            .clone()
            .unwrap()
            .into_make_service_with_connect_info::<SocketAddr>(),
    )
    .unwrap();
    (server, boot.app_context)
}

#[tokio::test]
#[serial]
async fn register_is_refused_by_default_and_creates_nothing() {
    let (server, ctx) = default_server().await;
    let res = server
        .post("/api/auth/register")
        .json(&json!({"name": "x", "email": "new@example.com", "password": "password123"}))
        .await;
    assert_eq!(res.status_code(), 404);
    assert!(
        loco_admin::models::users::Model::find_by_email(&ctx.db, "new@example.com")
            .await
            .is_err(),
        "no account may be created"
    );
    assert_eq!(ctx.mailer.as_ref().unwrap().deliveries().count, 0);
}

#[tokio::test]
#[serial]
async fn verified_users_can_log_in_and_use_the_api_when_registration_is_off() {
    let (server, ctx) = default_server().await;
    prepare_data::create_verified_user(&ctx, "op@example.com", "password123").await;
    let res = server
        .post("/api/auth/login")
        .json(&json!({"email": "op@example.com", "password": "password123"}))
        .await;
    assert_eq!(res.status_code(), 200);
    let token = res.json::<serde_json::Value>()["token"]
        .as_str()
        .unwrap()
        .to_string();
    let (name, value) = prepare_data::auth_header(&token);
    let res = server
        .get("/api/auth/current")
        .add_header(name, value)
        .await;
    assert_eq!(res.status_code(), 200);
}

#[tokio::test]
#[serial]
async fn unverified_user_with_correct_password_gets_the_same_401_as_a_wrong_password() {
    let (server, ctx) = default_server().await;
    let user = loco_admin::models::users::Model::create_with_password(
        &ctx.db,
        &loco_admin::models::users::RegisterParams {
            email: "unv@example.com".into(),
            password: "password123".into(),
            name: "unverified".into(),
        },
    )
    .await
    .unwrap();
    assert!(user.email_verified_at.is_none());

    let good = server
        .post("/api/auth/login")
        .json(&json!({"email": "unv@example.com", "password": "password123"}))
        .await;
    let bad = server
        .post("/api/auth/login")
        .json(&json!({"email": "unv@example.com", "password": "wrong"}))
        .await;
    assert_eq!(good.status_code(), 401);
    assert_eq!(bad.status_code(), 401);
    assert_eq!(
        good.text(),
        bad.text(),
        "no oracle for password correctness"
    );
}
