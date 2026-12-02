//! Fixtures shared by the GCP client tests, in the shape of `config::testing`.

use wiremock::matchers::{method, path as path_is, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Serve a two-page Google list at `path`: `first` carries
/// `"nextPageToken": "page-2"`, and a request for that token gets `second`.
///
/// The `pageToken` mock is mounted first on purpose. wiremock gives both mocks
/// the same priority and the first one mounted that matches wins, so the
/// unfiltered mock mounted first would answer page 2 as well and the client
/// would loop on page 1. Do not reorder the two mounts.
pub(crate) async fn mount_two_pages(
    server: &MockServer,
    path: &str,
    first: serde_json::Value,
    second: serde_json::Value,
) {
    let mut first = first;
    first
        .as_object_mut()
        .expect("the first page is a JSON object")
        .insert("nextPageToken".into(), "page-2".into());
    Mock::given(method("GET"))
        .and(path_is(path))
        .and(query_param("pageToken", "page-2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(second))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path_is(path))
        .respond_with(ResponseTemplate::new(200).set_body_json(first))
        .mount(server)
        .await;
}
