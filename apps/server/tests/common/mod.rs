#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::Router;
use diskora_server::api::{admin_router, AdminState, BootReadiness};
use diskora_server::auth::AdminToken;
use diskora_server::db::ClientStore;
use http_body_util::BodyExt;
use tempfile::TempDir;
use tower::ServiceExt;

pub const TOKEN: &str = "test-token-0123456789abcdefghijklmnopqrstuvwxyz";

pub struct Lab {
    pub dir: TempDir,
}

impl Lab {
    pub fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    pub fn catalog(&self) -> PathBuf {
        self.path("catalog.db")
    }

    pub fn write_token(&self) -> PathBuf {
        let path = self.path("admin.token");
        std::fs::write(&path, format!("{TOKEN}\n")).unwrap();
        restrict(&path);
        path
    }

    pub async fn store(&self) -> ClientStore {
        ClientStore::open(&self.catalog()).await.unwrap()
    }
}

#[cfg(unix)]
pub fn restrict(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

#[cfg(not(unix))]
pub fn restrict(_path: &Path) {}

pub fn admin(store: ClientStore) -> Router {
    admin_router(AdminState {
        store,
        token: Arc::new(AdminToken::new(TOKEN).unwrap()),
        boot: Arc::new(BootReadiness::Disabled),
        storage: None,
    })
}

pub struct Reply {
    pub status: StatusCode,
    pub headers: axum::http::HeaderMap,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn text(&self) -> String {
        String::from_utf8(self.body.clone()).unwrap()
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap()
    }
}

pub async fn call(
    router: &Router,
    method: Method,
    uri: &str,
    token: Option<&str>,
    body: Option<serde_json::Value>,
) -> Reply {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    let request = match body {
        Some(json) => builder
            .header("content-type", "application/json")
            .body(Body::from(json.to_string()))
            .unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    };
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    Reply {
        status,
        headers,
        body,
    }
}

pub async fn get(router: &Router, uri: &str, token: Option<&str>) -> Reply {
    call(router, Method::GET, uri, token, None).await
}
