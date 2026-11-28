mod common;

use axum::http::{Method, StatusCode};
use common::{admin, call, get, Lab, TOKEN};
use diskora_server::db::{ClientState, Profile};
use diskora_server::MacAddress;
use serde_json::json;

#[tokio::test]
async fn concurrent_discoveries_with_equivalent_mac_share_one_id() {
    let lab = Lab::new();
    let store = lab.store().await;
    let upper: MacAddress = "52:54:00:AB:CD:EF".parse().unwrap();
    let lower: MacAddress = "52-54-00-ab-cd-ef".parse().unwrap();

    let mut tasks = Vec::new();
    for i in 0..16 {
        let store = store.clone();
        let mac = if i % 2 == 0 { upper } else { lower };
        tasks.push(tokio::spawn(
            async move { store.discover(mac).await.unwrap() },
        ));
    }
    let mut ids = Vec::new();
    for task in tasks {
        ids.push(task.await.unwrap().id);
    }
    ids.dedup();
    assert_eq!(ids.len(), 1, "discoveries produced different IDs: {ids:?}");
    assert_eq!(store.count().await.unwrap(), 1);

    let client = store.list().await.unwrap().remove(0);
    assert_eq!(client.mac.to_string(), "52:54:00:ab:cd:ef");
    assert_eq!(client.state, ClientState::Discovered);
    assert_eq!(client.profile, None);
}

#[tokio::test]
async fn enroll_and_assign_through_api_and_persist() {
    let lab = Lab::new();
    let store = lab.store().await;
    let discovered = store
        .discover("52:54:00:00:00:01".parse().unwrap())
        .await
        .unwrap();
    let router = admin(store.clone());
    let id = discovered.id;

    // Assignment before enrollment is a conflict and changes nothing.
    let reply = call(
        &router,
        Method::PUT,
        &format!("/api/v1/clients/{id}/assignment"),
        Some(TOKEN),
        Some(json!({ "profile": "linux-diagnostic" })),
    )
    .await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert_eq!(reply.json()["error"]["code"], "client_not_enrolled");
    assert_eq!(store.get(id).await.unwrap().unwrap().profile, None);

    let enroll = |router| async move {
        call(
            router,
            Method::POST,
            &format!("/api/v1/clients/{id}/enroll"),
            Some(TOKEN),
            None,
        )
        .await
    };
    let reply = enroll(&router).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.json()["state"], "enrolled");
    assert_eq!(reply.json()["id"], id.to_string());

    let reply = call(
        &router,
        Method::PUT,
        &format!("/api/v1/clients/{id}/assignment"),
        Some(TOKEN),
        Some(json!({ "profile": "linux-diagnostic" })),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.json()["profile"], "linux-diagnostic");

    // A repeat enroll preserves the client and its assignment.
    let reply = enroll(&router).await;
    assert_eq!(reply.status, StatusCode::OK);
    let body = reply.json();
    assert_eq!(body["id"], id.to_string());
    assert_eq!(body["state"], "enrolled");
    assert_eq!(body["profile"], "linux-diagnostic");

    let reply = get(&router, "/api/v1/clients", Some(TOKEN)).await;
    assert_eq!(reply.status, StatusCode::OK);
    let clients = reply.json()["clients"].as_array().unwrap().clone();
    assert_eq!(clients.len(), 1);
    assert_eq!(clients[0]["mac"], "52:54:00:00:00:01");

    // Reopen the catalog from disk.
    drop(router);
    store.close().await;
    let reopened = lab.store().await;
    let client = reopened.get(id).await.unwrap().expect("client persisted");
    assert_eq!(client.state, ClientState::Enrolled);
    assert_eq!(client.profile, Some(Profile::LinuxDiagnostic));
    assert_eq!(reopened.count().await.unwrap(), 1);
}

#[tokio::test]
async fn missing_or_invalid_tokens_are_rejected() {
    let lab = Lab::new();
    let store = lab.store().await;
    let id = store
        .discover("52:54:00:00:00:02".parse().unwrap())
        .await
        .unwrap()
        .id;
    let router = admin(store.clone());
    let wrong = format!("{TOKEN}x");

    let requests: Vec<(Method, String, Option<serde_json::Value>)> = vec![
        (Method::GET, "/api/v1/health".into(), None),
        (Method::GET, "/api/v1/clients".into(), None),
        (Method::POST, format!("/api/v1/clients/{id}/enroll"), None),
        (
            Method::PUT,
            format!("/api/v1/clients/{id}/assignment"),
            Some(json!({ "profile": "linux-diagnostic" })),
        ),
    ];
    for (method, uri, body) in requests {
        for token in [None, Some(wrong.as_str()), Some("")] {
            let reply = call(&router, method.clone(), &uri, token, body.clone()).await;
            assert_eq!(
                reply.status,
                StatusCode::UNAUTHORIZED,
                "{method} {uri} token={token:?}"
            );
            assert_eq!(reply.headers["www-authenticate"], "Bearer");
            assert_eq!(reply.json()["error"]["code"], "unauthorized");
        }
    }
    let client = store.get(id).await.unwrap().unwrap();
    assert_eq!(
        client.state,
        ClientState::Discovered,
        "unauthenticated enroll took effect"
    );
}

#[tokio::test]
async fn unknown_and_malformed_ids_and_bodies() {
    let lab = Lab::new();
    let store = lab.store().await;
    let router = admin(store.clone());

    let reply = call(
        &router,
        Method::POST,
        "/api/v1/clients/00000000-0000-4000-8000-000000000000/enroll",
        Some(TOKEN),
        None,
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(reply.json()["error"]["code"], "client_not_found");

    let reply = call(
        &router,
        Method::POST,
        "/api/v1/clients/not-a-uuid/enroll",
        Some(TOKEN),
        None,
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.json()["error"]["code"], "invalid_client_id");

    let id = store
        .discover("52:54:00:00:00:03".parse().unwrap())
        .await
        .unwrap()
        .id;
    store.enroll(id).await.unwrap();
    for body in [
        json!({ "profile": "windows" }),
        json!({ "profile": "linux-diagnostic", "x": 1 }),
        json!({}),
    ] {
        let reply = call(
            &router,
            Method::PUT,
            &format!("/api/v1/clients/{id}/assignment"),
            Some(TOKEN),
            Some(body.clone()),
        )
        .await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(reply.json()["error"]["code"], "invalid_request");
    }
    assert_eq!(store.get(id).await.unwrap().unwrap().profile, None);
}

#[tokio::test]
async fn readiness_reports_catalog_and_boot() {
    let lab = Lab::new();
    let router = admin(lab.store().await);
    let reply = get(&router, "/api/v1/health", Some(TOKEN)).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        reply.json(),
        json!({ "status": "ready", "catalog": "ok", "boot": "disabled", "storage": "disabled" })
    );
}

#[tokio::test]
async fn readiness_is_unavailable_when_boot_config_fails() {
    use diskora_server::api::{admin_router, AdminState, BootReadiness};
    use diskora_server::auth::AdminToken;
    use std::sync::Arc;

    let lab = Lab::new();
    let router = admin_router(AdminState {
        store: lab.store().await,
        token: Arc::new(AdminToken::new(TOKEN).unwrap()),
        boot: Arc::new(BootReadiness::Unavailable(
            "kernel checksum mismatch".into(),
        )),
        storage: None,
    });
    let reply = get(&router, "/api/v1/health", Some(TOKEN)).await;
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply.json()["status"], "unavailable");
    assert_eq!(reply.json()["boot"], "unavailable");
}

#[tokio::test]
async fn readiness_is_unavailable_when_catalog_fails() {
    let lab = Lab::new();
    let store = lab.store().await;
    let router = admin(store.clone());
    store.close().await;
    let reply = get(&router, "/api/v1/health", Some(TOKEN)).await;
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply.json()["catalog"], "unavailable");
}
