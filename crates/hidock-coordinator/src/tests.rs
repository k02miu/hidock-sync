use std::{sync::Barrier, thread};

use axum::body::{to_bytes, Body};
use serde_json::{json, Value};
use tower::ServiceExt;

use super::*;

const KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const TOKEN: &str = "test-bearer-token-that-is-more-than-32-bytes";

fn reservation(prefix: &str) -> Reservation {
    Reservation {
        primary_id: format!("{prefix}_audio"),
        sidecar_id: Some(format!("{prefix}_json")),
        parent_id: Some(format!("{prefix}_folder")),
    }
}

#[test]
fn racing_candidates_keep_one_immutable_reservation_after_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("coordinator.sqlite3");
    let first_store = Store::open(&path).unwrap();
    let second_store = Store::open(&path).unwrap();
    let barrier = Barrier::new(2);

    let (first, second) = thread::scope(|scope| {
        let first = scope.spawn(|| {
            barrier.wait();
            first_store.reserve(KEY, reservation("first")).unwrap()
        });
        let second = scope.spawn(|| {
            barrier.wait();
            second_store.reserve(KEY, reservation("second")).unwrap()
        });
        (first.join().unwrap(), second.join().unwrap())
    });

    assert_eq!(first, second);
    assert!(first == reservation("first") || first == reservation("second"));
    drop(first_store);
    drop(second_store);
    let restarted = Store::open(&path).unwrap();
    assert_eq!(restarted.lookup(KEY).unwrap().unwrap(), first);
    assert_eq!(restarted.reserve(KEY, reservation("third")).unwrap(), first);
}

fn request(method: &str, key: &str, token: &str, body: Option<Value>) -> Request {
    axum::http::Request::builder()
        .method(method)
        .uri(format!("/v1/allocations/{key}"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(
            body.map(|value| value.to_string())
                .map_or_else(Body::empty, Body::from),
        )
        .unwrap()
}

#[tokio::test]
async fn api_authenticates_validates_and_returns_the_winner() {
    let dir = tempfile::tempdir().unwrap();
    let db = Store::open(&dir.path().join("coordinator.sqlite3")).unwrap();
    let app = router(db, Sha256::digest(TOKEN.as_bytes()).into());
    let response = app
        .clone()
        .oneshot(request("GET", KEY, "incorrect", None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let response = app
        .clone()
        .oneshot(request("GET", KEY, TOKEN, None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    for (key, body) in [
        ("not-a-key", json!(reservation("valid"))),
        (
            KEY,
            json!({"primary_id":"audio","sidecar_id":"json","parent_id":null}),
        ),
        (
            KEY,
            json!({"primary_id":"same","sidecar_id":"same","parent_id":"folder"}),
        ),
        (
            KEY,
            json!({"primary_id":"unsafe/id","sidecar_id":null,"parent_id":null}),
        ),
    ] {
        let response = app
            .clone()
            .oneshot(request("PUT", key, TOKEN, Some(body)))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    let winner = reservation("valid");
    for (method, body) in [
        ("PUT", Some(json!(winner))),
        ("PUT", Some(json!(reservation("loser")))),
        ("GET", None),
    ] {
        let response = app
            .clone()
            .oneshot(request(method, KEY, TOKEN, body))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Reservation>(&body).unwrap(),
            winner
        );
    }
}
