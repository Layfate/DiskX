//! The stable admin API surface (1.0): `docs/api/v1.md`, the policy table
//! and the router must agree. Changing the surface means changing all
//! three, deliberately, under the compatibility policy in
//! docs/compatibility.md.

mod common;

use std::collections::BTreeSet;

use axum::http::{Method, StatusCode};
use common::{admin, call, Lab, TOKEN};
use diskora_server::access::POLICY;

fn documented() -> BTreeSet<(String, String, String)> {
    let doc = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/api/v1.md"))
        .expect("docs/api/v1.md");
    doc.lines()
        .filter_map(|line| {
            // | `GET` | `/clients` | viewer | ... |
            let cells: Vec<&str> = line.split('|').map(str::trim).collect();
            if cells.len() < 5 {
                return None;
            }
            let method = cells[1].strip_prefix('`')?.strip_suffix('`')?;
            let path = cells[2].strip_prefix('`')?.strip_suffix('`')?;
            if !method.chars().all(|c| c.is_ascii_uppercase()) || !path.starts_with('/') {
                return None;
            }
            Some((method.to_owned(), path.to_owned(), cells[3].to_owned()))
        })
        .collect()
}

#[test]
fn the_documented_surface_is_the_policy_table() {
    let policy: BTreeSet<(String, String, String)> = POLICY
        .iter()
        .map(|(m, p, r)| ((*m).to_owned(), (*p).to_owned(), r.as_str().to_owned()))
        .collect();
    assert_eq!(policy.len(), POLICY.len(), "duplicate entries in POLICY");
    let doc = documented();
    let missing: Vec<_> = policy.difference(&doc).collect();
    let extra: Vec<_> = doc.difference(&policy).collect();
    assert!(
        missing.is_empty() && extra.is_empty(),
        "docs/api/v1.md and access::POLICY differ.\nnot documented: {missing:#?}\ndocumented but not served: {extra:#?}"
    );
}

#[tokio::test]
async fn every_documented_route_is_served() {
    let lab = Lab::new();
    let router = admin(lab.store().await);
    for (method, pattern, _) in POLICY {
        // The event stream never ends; the management tests cover it.
        if *pattern == "/events" {
            continue;
        }
        let path = pattern
            .replace("{id}", "00000000-0000-0000-0000-000000000000")
            .replace("{snapshot}", "00000000-0000-0000-0000-000000000000")
            .replace("{image}", "x")
            .replace("{game}", "x")
            .replace("{number}", "1");
        let method: Method = method.parse().unwrap();
        let reply = call(
            &router,
            method.clone(),
            &format!("/api/v1{path}"),
            Some(TOKEN),
            Some(serde_json::json!({})),
        )
        .await;
        assert_ne!(
            reply.status,
            StatusCode::METHOD_NOT_ALLOWED,
            "{method} {pattern} is not routed"
        );
        let body = String::from_utf8_lossy(&reply.body);
        assert!(
            !(reply.status == StatusCode::NOT_FOUND && body.trim().is_empty()),
            "{method} {pattern} is not routed"
        );
        assert!(
            !body.contains("policy_missing"),
            "{method} {pattern} has no policy"
        );
    }
    // And something undocumented is not.
    let reply = call(
        &router,
        Method::GET,
        "/api/v1/not-a-route",
        Some(TOKEN),
        None,
    )
    .await;
    assert!(
        matches!(reply.status, StatusCode::NOT_FOUND | StatusCode::FORBIDDEN),
        "{}",
        reply.status
    );
}
