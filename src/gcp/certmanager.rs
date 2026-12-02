use anyhow::Result;
use serde::Deserialize;
use serde_json::json;

use super::{is_not_found, GcpClient, Operation};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DnsAuthorization {
    pub name: String,
    pub cname_name: String,
    pub cname_data: String,
}

#[derive(Deserialize)]
struct RawDnsAuthorization {
    #[serde(default)]
    name: String,
    #[serde(default, rename = "dnsResourceRecord")]
    record: Option<RawDnsRecord>,
}

#[derive(Deserialize)]
struct RawDnsRecord {
    #[serde(default)]
    name: String,
    #[serde(default)]
    data: String,
}

impl From<RawDnsAuthorization> for DnsAuthorization {
    fn from(r: RawDnsAuthorization) -> Self {
        let record = r.record;
        DnsAuthorization {
            name: r.name,
            cname_name: record.as_ref().map(|c| c.name.clone()).unwrap_or_default(),
            cname_data: record.map(|c| c.data).unwrap_or_default(),
        }
    }
}

fn parent(client: &GcpClient, project: &str) -> String {
    format!(
        "{}/projects/{project}/locations/global",
        client.endpoints.certmanager
    )
}

// The DNS authorization proves domain ownership; its CNAME goes into Cloud DNS
pub async fn ensure_dns_authorization(
    client: &GcpClient,
    project: &str,
    name: &str,
    domain: &str,
) -> Result<DnsAuthorization> {
    let base = format!("{}/dnsAuthorizations", parent(client, project));
    let url = format!("{base}/{name}");
    match client.get::<RawDnsAuthorization>(&url).await {
        Ok(raw) => return Ok(raw.into()),
        Err(e) if is_not_found(&e) => {}
        Err(e) => return Err(e),
    }
    let body = json!({"domain": domain, "type": "FIXED_RECORD"});
    let op: Operation = client
        .post(&format!("{base}?dnsAuthorizationId={name}"), &body)
        .await?;
    client
        .wait_operation_at(&op, &client.endpoints.certmanager)
        .await?;
    let raw: RawDnsAuthorization = client.get(&url).await?;
    Ok(raw.into())
}

// Certificate Manager answers a delete with a long-running operation. Dropping
// it let the teardown go on to the next resource while this one was still
// being deleted, and the next was refused for a resource still in use. An
// already-missing resource is the end state asked for, not an error.
async fn delete_and_wait(client: &GcpClient, url: &str) -> Result<()> {
    match client.delete(url).await {
        Ok(Some(op)) => {
            client
                .wait_operation_at(&op, &client.endpoints.certmanager)
                .await
        }
        Ok(None) => Ok(()),
        Err(e) if is_not_found(&e) => Ok(()),
        Err(e) => Err(e),
    }
}

pub async fn delete_dns_authorization(client: &GcpClient, project: &str, name: &str) -> Result<()> {
    let url = format!("{}/dnsAuthorizations/{name}", parent(client, project));
    delete_and_wait(client, &url).await
}

pub async fn ensure_certificate(
    client: &GcpClient,
    project: &str,
    name: &str,
    domains: &[String],
    dns_authorizations: &[String],
) -> Result<()> {
    let base = format!("{}/certificates", parent(client, project));
    let url = format!("{base}/{name}");
    match client.get::<serde_json::Value>(&url).await {
        Ok(_) => return Ok(()),
        Err(e) if is_not_found(&e) => {}
        Err(e) => return Err(e),
    }
    let body = json!({
        "managed": {"domains": domains, "dnsAuthorizations": dns_authorizations}
    });
    let op: Operation = client
        .post(&format!("{base}?certificateId={name}"), &body)
        .await?;
    client
        .wait_operation_at(&op, &client.endpoints.certmanager)
        .await
}

// A certificate that does not exist yet reads as MISSING, so doctor and the
// relay progress display can treat both cases the same way
pub async fn certificate_state(client: &GcpClient, project: &str, name: &str) -> Result<String> {
    let url = format!("{}/certificates/{name}", parent(client, project));
    match client.get::<serde_json::Value>(&url).await {
        Ok(v) => Ok(v
            .get("managed")
            .and_then(|m| m.get("state"))
            .and_then(|s| s.as_str())
            .unwrap_or("UNKNOWN")
            .to_string()),
        Err(e) if is_not_found(&e) => Ok("MISSING".to_string()),
        Err(e) => Err(e),
    }
}

pub async fn delete_certificate(client: &GcpClient, project: &str, name: &str) -> Result<()> {
    let url = format!("{}/certificates/{name}", parent(client, project));
    delete_and_wait(client, &url).await
}

pub async fn ensure_certificate_map(client: &GcpClient, project: &str, name: &str) -> Result<()> {
    let base = format!("{}/certificateMaps", parent(client, project));
    let url = format!("{base}/{name}");
    match client.get::<serde_json::Value>(&url).await {
        Ok(_) => return Ok(()),
        Err(e) if is_not_found(&e) => {}
        Err(e) => return Err(e),
    }
    let op: Operation = client
        .post(&format!("{base}?certificateMapId={name}"), &json!({}))
        .await?;
    client
        .wait_operation_at(&op, &client.endpoints.certmanager)
        .await
}

pub async fn delete_certificate_map(client: &GcpClient, project: &str, name: &str) -> Result<()> {
    let url = format!("{}/certificateMaps/{name}", parent(client, project));
    delete_and_wait(client, &url).await
}

pub async fn ensure_certificate_map_entry(
    client: &GcpClient,
    project: &str,
    map: &str,
    entry: &str,
    hostname: &str,
    certificate: &str,
) -> Result<()> {
    let base = format!(
        "{}/certificateMaps/{map}/certificateMapEntries",
        parent(client, project)
    );
    let url = format!("{base}/{entry}");
    match client.get::<serde_json::Value>(&url).await {
        Ok(_) => return Ok(()),
        Err(e) if is_not_found(&e) => {}
        Err(e) => return Err(e),
    }
    let body = json!({"hostname": hostname, "certificates": [certificate]});
    let op: Operation = client
        .post(&format!("{base}?certificateMapEntryId={entry}"), &body)
        .await?;
    client
        .wait_operation_at(&op, &client.endpoints.certmanager)
        .await
}

pub async fn delete_certificate_map_entry(
    client: &GcpClient,
    project: &str,
    map: &str,
    entry: &str,
) -> Result<()> {
    let url = format!(
        "{}/certificateMaps/{map}/certificateMapEntries/{entry}",
        parent(client, project)
    );
    delete_and_wait(client, &url).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gcp::GcpClient;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn ensure_dns_authorization_returns_the_existing_cname() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(
                "/projects/p/locations/global/dnsAuthorizations/gt-dev",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "name": "projects/p/locations/global/dnsAuthorizations/gt-dev",
                "domain": "dev.example.com",
                "dnsResourceRecord": {
                    "name": "_acme-challenge.dev.example.com.",
                    "type": "CNAME",
                    "data": "1234.authorize.certificatemanager.goog."
                }
            })))
            .mount(&server)
            .await;

        let auth = ensure_dns_authorization(
            &GcpClient::for_mock(&server),
            "p",
            "gt-dev",
            "dev.example.com",
        )
        .await
        .expect("auth");
        assert_eq!(auth.cname_name, "_acme-challenge.dev.example.com.");
        assert_eq!(auth.cname_data, "1234.authorize.certificatemanager.goog.");
    }

    #[tokio::test]
    async fn certificate_state_reports_the_provisioning_state() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/projects/p/locations/global/certificates/gt-dev"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "name": "projects/p/locations/global/certificates/gt-dev",
                "managed": {"state": "PROVISIONING"}
            })))
            .mount(&server)
            .await;

        let state = certificate_state(&GcpClient::for_mock(&server), "p", "gt-dev")
            .await
            .expect("state");
        assert_eq!(state, "PROVISIONING");
    }

    #[tokio::test]
    async fn certificate_state_is_missing_when_the_certificate_does_not_exist() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
                "error": {"code": 404, "message": "not found"}
            })))
            .mount(&server)
            .await;

        let state = certificate_state(&GcpClient::for_mock(&server), "p", "gt-dev")
            .await
            .expect("state");
        assert_eq!(state, "MISSING");
    }

    // The deletes are sequenced by the caller (entry, map, certificate,
    // authorisation): each one has to be finished before the next starts, or
    // the next is refused for a resource still in use
    #[tokio::test]
    async fn every_certificate_manager_delete_waits_for_its_operation() {
        type Delete = for<'a> fn(
            &'a GcpClient,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<()>> + 'a>,
        >;
        let cases: Vec<(&str, &str, Delete)> = vec![
            ("dnsAuthorizations/a", "dns authorization", |c| {
                Box::pin(delete_dns_authorization(c, "p", "a"))
            }),
            ("certificates/a", "certificate", |c| {
                Box::pin(delete_certificate(c, "p", "a"))
            }),
            ("certificateMaps/a", "certificate map", |c| {
                Box::pin(delete_certificate_map(c, "p", "a"))
            }),
            (
                "certificateMaps/m/certificateMapEntries/a",
                "certificate map entry",
                |c| Box::pin(delete_certificate_map_entry(c, "p", "m", "a")),
            ),
        ];
        for (resource, what, delete) in cases {
            let server = MockServer::start().await;
            let op = "/projects/p/locations/global/operations/op-1";
            Mock::given(method("DELETE"))
                .and(path(format!("/projects/p/locations/global/{resource}")))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "name": op.trim_start_matches('/'),
                    "done": false
                })))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path(op))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "name": op.trim_start_matches('/'),
                    "done": true
                })))
                .mount(&server)
                .await;

            delete(&GcpClient::for_mock(&server)).await.expect(what);
            let seen: Vec<String> = server
                .received_requests()
                .await
                .expect("requests")
                .iter()
                .map(|r| format!("{} {}", r.method, r.url.path()))
                .collect();
            assert_eq!(
                seen.last().map(String::as_str),
                Some(format!("GET {op}").as_str()),
                "the {what} delete returned before its operation was polled: {seen:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_delete_of_something_already_gone_needs_no_operation() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
                "error": {"code": 404, "message": "not found"}
            })))
            .mount(&server)
            .await;
        delete_certificate(&GcpClient::for_mock(&server), "p", "a")
            .await
            .expect("already gone");
    }

    fn denied() -> ResponseTemplate {
        ResponseTemplate::new(403).set_body_json(serde_json::json!({
            "error": {"code": 403, "message": "permission denied"}
        }))
    }

    fn missing() -> ResponseTemplate {
        ResponseTemplate::new(404).set_body_json(serde_json::json!({
            "error": {"code": 404, "message": "not found"}
        }))
    }

    fn finished_operation() -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "name": "projects/p/locations/global/operations/op-1",
            "done": true
        }))
    }

    async fn posts_to(server: &MockServer) -> Vec<(String, serde_json::Value)> {
        server
            .received_requests()
            .await
            .expect("requests")
            .iter()
            .filter(|r| r.method.as_str() == "POST")
            .map(|r| {
                (
                    format!("{}?{}", r.url.path(), r.url.query().unwrap_or_default()),
                    serde_json::from_slice(&r.body).expect("a JSON body"),
                )
            })
            .collect()
    }

    type Ensure = for<'a> fn(
        &'a GcpClient,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<()>> + 'a>,
    >;

    // The four `ensure_*` that create what is missing: each one reads first,
    // creates only on a 404, waits for the create, and reports any other
    // failure instead of building on it
    fn ensures() -> Vec<(&'static str, &'static str, Ensure)> {
        vec![
            ("certificates/gt-dev", "certificate", |c| {
                Box::pin(async move {
                    ensure_certificate(
                        c,
                        "p",
                        "gt-dev",
                        &["dev.example.com".to_string()],
                        &["auth-1".to_string()],
                    )
                    .await
                })
            }),
            ("certificateMaps/gt-dev", "certificate map", |c| {
                Box::pin(ensure_certificate_map(c, "p", "gt-dev"))
            }),
            (
                "certificateMaps/m/certificateMapEntries/gt-dev",
                "certificate map entry",
                |c| {
                    Box::pin(ensure_certificate_map_entry(
                        c,
                        "p",
                        "m",
                        "gt-dev",
                        "dev.example.com",
                        "certs-1",
                    ))
                },
            ),
        ]
    }

    #[tokio::test]
    async fn an_ensure_creates_what_is_missing_and_waits_for_the_create() {
        for (resource, what, ensure) in ensures() {
            let server = MockServer::start().await;
            let global = "/projects/p/locations/global";
            Mock::given(method("GET"))
                .and(path(format!("{global}/{resource}")))
                .respond_with(missing())
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "name": "projects/p/locations/global/operations/op-1",
                    "done": false
                })))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path(format!("{global}/operations/op-1")))
                .respond_with(finished_operation())
                .mount(&server)
                .await;

            ensure(&GcpClient::for_mock(&server))
                .await
                .unwrap_or_else(|e| panic!("{what}: {e:#}"));
            assert_eq!(posts_to(&server).await.len(), 1, "{what} is created once");
            let last = server.received_requests().await.expect("requests");
            assert_eq!(
                last.last().map(|r| r.url.path().to_string()).as_deref(),
                Some(format!("{global}/operations/op-1").as_str()),
                "{what}: the ensure returned before the create finished"
            );
        }
    }

    #[tokio::test]
    async fn an_ensure_leaves_what_exists_alone() {
        for (resource, what, ensure) in ensures() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path(format!("/projects/p/locations/global/{resource}")))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
                .mount(&server)
                .await;

            ensure(&GcpClient::for_mock(&server))
                .await
                .unwrap_or_else(|e| panic!("{what}: {e:#}"));
            assert!(posts_to(&server).await.is_empty(), "{what}");
        }
    }

    #[tokio::test]
    async fn an_ensure_that_cannot_read_does_not_create() {
        for (_, what, ensure) in ensures() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(denied())
                .mount(&server)
                .await;

            let err = ensure(&GcpClient::for_mock(&server)).await.expect_err(what);
            assert!(
                format!("{err:#}").contains("permission denied"),
                "{what}: {err:#}"
            );
            assert!(
                posts_to(&server).await.is_empty(),
                "{what}: a 403 is not a missing resource"
            );
        }
    }

    #[tokio::test]
    async fn the_create_bodies_carry_what_was_asked_for() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(missing())
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(finished_operation())
            .mount(&server)
            .await;
        ensure_certificate(
            &GcpClient::for_mock(&server),
            "p",
            "gt-dev",
            &["dev.example.com".to_string()],
            &["auth-1".to_string()],
        )
        .await
        .expect("certificate");
        let posts = posts_to(&server).await;
        assert_eq!(
            posts[0].0,
            "/projects/p/locations/global/certificates?certificateId=gt-dev"
        );
        assert_eq!(
            posts[0].1,
            serde_json::json!({"managed": {
                "domains": ["dev.example.com"], "dnsAuthorizations": ["auth-1"]
            }})
        );
    }

    #[tokio::test]
    async fn a_dns_authorization_that_is_missing_is_created_and_read_back() {
        let server = MockServer::start().await;
        let url = "/projects/p/locations/global/dnsAuthorizations/gt-dev";
        Mock::given(method("GET"))
            .and(path(url))
            .respond_with(missing())
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(finished_operation())
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(url))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "name": "projects/p/locations/global/dnsAuthorizations/gt-dev",
                "dnsResourceRecord": {"name": "_acme.dev.example.com.", "data": "x.goog."}
            })))
            .mount(&server)
            .await;

        let auth = ensure_dns_authorization(
            &GcpClient::for_mock(&server),
            "p",
            "gt-dev",
            "dev.example.com",
        )
        .await
        .expect("auth");
        assert_eq!(auth.cname_name, "_acme.dev.example.com.");
        let posts = posts_to(&server).await;
        assert_eq!(posts.len(), 1);
        assert_eq!(
            posts[0].0,
            "/projects/p/locations/global/dnsAuthorizations?dnsAuthorizationId=gt-dev"
        );
        assert_eq!(
            posts[0].1,
            serde_json::json!({"domain": "dev.example.com", "type": "FIXED_RECORD"})
        );
    }

    #[tokio::test]
    async fn a_dns_authorization_that_cannot_be_read_is_not_created() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(denied())
            .mount(&server)
            .await;
        ensure_dns_authorization(
            &GcpClient::for_mock(&server),
            "p",
            "gt-dev",
            "d.example.com",
        )
        .await
        .expect_err("a 403 is not a missing authorization");
        assert!(posts_to(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_certificate_state_that_cannot_be_read_is_an_error_not_missing() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(denied())
            .mount(&server)
            .await;
        let err = certificate_state(&GcpClient::for_mock(&server), "p", "gt-dev")
            .await
            .expect_err("a 403 must not read as MISSING");
        assert!(format!("{err:#}").contains("permission denied"), "{err:#}");
    }

    #[tokio::test]
    async fn a_delete_refused_for_another_reason_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .respond_with(denied())
            .mount(&server)
            .await;
        let err = delete_certificate(&GcpClient::for_mock(&server), "p", "a")
            .await
            .expect_err("only a 404 is already gone");
        assert!(format!("{err:#}").contains("permission denied"), "{err:#}");
    }
}
