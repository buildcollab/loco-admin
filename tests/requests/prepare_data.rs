use axum::http::{HeaderName, HeaderValue};
use loco_admin::{
    models::users::{self, RegisterParams},
    views::auth::LoginResponse,
};
use loco_rs::{app::AppContext, TestServer};
use sea_orm::IntoActiveModel;

const USER_EMAIL: &str = "test@loco.com";
const USER_PASSWORD: &str = "1234";

pub struct LoggedInUser {
    pub user: users::Model,
    pub token: String,
}

/// Create a verified user straight through the model (registration is disabled
/// by default, and verification is required to log in), then log in over HTTP.
pub async fn init_user_login(request: &TestServer, ctx: &AppContext) -> LoggedInUser {
    create_verified_user(ctx, USER_EMAIL, USER_PASSWORD).await;

    let response = request
        .post("/api/auth/login")
        .json(&serde_json::json!({
            "email": USER_EMAIL,
            "password": USER_PASSWORD
        }))
        .await;

    let login_response: LoginResponse = serde_json::from_str(&response.text()).unwrap();

    LoggedInUser {
        user: users::Model::find_by_email(&ctx.db, USER_EMAIL)
            .await
            .unwrap(),
        token: login_response.token,
    }
}

pub async fn create_verified_user(ctx: &AppContext, email: &str, password: &str) -> users::Model {
    let user = users::Model::create_with_password(
        &ctx.db,
        &RegisterParams {
            email: email.to_string(),
            password: password.to_string(),
            name: "loco".to_string(),
        },
    )
    .await
    .unwrap();
    user.into_active_model().verified(&ctx.db).await.unwrap()
}

pub fn auth_header(token: &str) -> (HeaderName, HeaderValue) {
    let auth_header_value = HeaderValue::from_str(&format!("Bearer {}", &token)).unwrap();

    (HeaderName::from_static("authorization"), auth_header_value)
}
