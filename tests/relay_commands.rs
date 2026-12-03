// `relay` and `domains` as a person types them. stdin is null in the harness,
// so a confirmation reads EOF and takes its default, no, and a prompt takes its
// default: that is what lets the questions run without a terminal. Nothing
// past a confirmation runs here; the GCP calls behind it have component tests
// in src/expose and src/gcp.

mod common;

use common::{text, Harness, CONFIG, LOGGED_IN_STUB};
use serde_json::json;
use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PROJECT: &str = "/projects/example-dev-1a2b";

const RELAY: &str = r#"selected_account = "demo"

[[accounts]]
name = "demo"
gcloud_configuration = "work"
project = "example-dev-1a2b"
default_zone = "europe-west1-b"

[accounts.expose]
relay_instance = "gt-demo-relay"
relay_zone = "europe-west1-b"
network = "default"
default_domain = "example.com"

[[accounts.expose.domains]]
domain = "example.com"
managed_zone = "example-zone"

[[accounts.expose.domains]]
domain = "example.org"
managed_zone = "example-org-zone"
"#;

fn harness(server: &MockServer, config: &str) -> Harness {
    Harness::build(&[("gcloud", LOGGED_IN_STUB)], config, None).with_gcp(server)
}

fn ok(out: &std::process::Output) -> String {
    let stdout = text(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {}",
        text(&out.stderr)
    );
    stdout
}

/// The relay's parts as `relay::relay_status` asks for them, by the names
/// `expose::naming::Names` gives account `demo`
async fn serve_relay(server: &MockServer, forwarding_rule: u16) {
    Mock::given(method("GET"))
        .and(path(format!(
            "{PROJECT}/zones/europe-west1-b/instances/gt-demo-relay"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "name": "gt-demo-relay",
            "status": "RUNNING",
            "machineType": "https://www.googleapis.com/compute/v1/projects/example-dev-1a2b/zones/europe-west1-b/machineTypes/e2-micro",
        })))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{PROJECT}/global/addresses/gt-demo-ip")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"address": "10.0.0.10"})))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{PROJECT}/global/forwardingRules/gt-demo-fr")))
        .respond_with(ResponseTemplate::new(forwarding_rule).set_body_json(json!({})))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path_regex(r"/locations/global/certificates/[^/]+$"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"managed": {"state": "ACTIVE"}})),
        )
        .mount(server)
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn relay_status_without_a_relay_says_how_to_make_one() {
    let server = MockServer::start().await;
    let h = harness(&server, CONFIG);
    let stdout = ok(&h.run(&["relay", "status"]));
    assert!(stdout.contains("gtunnel relay up"), "{stdout}");
}

#[tokio::test(flavor = "multi_thread")]
async fn relay_status_reports_each_part_and_each_certificate() {
    let server = MockServer::start().await;
    serve_relay(&server, 200).await;
    let h = harness(&server, RELAY);
    let stdout = ok(&h.run(&["relay", "status"]));
    for line in [
        "instance        RUNNING",
        "machine type    e2-micro",
        "address         10.0.0.10",
        "forwarding rule present",
        "certificate     example.com: ACTIVE",
        "certificate     example.org: ACTIVE",
    ] {
        assert!(stdout.contains(line), "no {line:?} in:\n{stdout}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn relay_status_with_a_missing_forwarding_rule_says_missing() {
    let server = MockServer::start().await;
    serve_relay(&server, 404).await;
    let h = harness(&server, RELAY);
    let stdout = ok(&h.run(&["relay", "status"]));
    assert!(stdout.contains("forwarding rule missing"), "{stdout}");
}

#[tokio::test(flavor = "multi_thread")]
async fn relay_up_asks_first_and_an_unanswered_question_cancels() {
    let server = MockServer::start().await;
    let h = harness(&server, CONFIG);
    let stdout = ok(&h.run(&["relay", "up", "--managed-zone", "example-zone"]));
    assert!(stdout.contains("Global forwarding rule"), "{stdout}");
    assert!(stdout.contains("Cancelled"), "{stdout}");
    // Any run brings config.toml to the current version, so what is checked is
    // the one thing a cancelled `relay up` must not have written
    let config = std::fs::read_to_string(h.config_path("config.toml")).unwrap();
    assert!(!config.contains("[accounts.expose]"), "{config}");
    let asked = server.received_requests().await.unwrap_or_default();
    assert!(asked.is_empty(), "GCP was called: {asked:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn relay_up_with_several_dns_zones_lists_them_and_takes_the_first() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("{PROJECT}/managedZones")))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"managedZones": [
                {"name": "example-zone", "dnsName": "example.com."},
                {"name": "example-org-zone", "dnsName": "example.org."},
            ]})),
        )
        .mount(&server)
        .await;
    let h = harness(&server, CONFIG);
    let stdout = ok(&h.run(&["relay", "up"]));
    assert!(stdout.contains("1. example-zone  example.com."), "{stdout}");
    assert!(
        stdout.contains("2. example-org-zone  example.org."),
        "{stdout}"
    );
    assert!(stdout.contains("Cancelled"), "{stdout}");
}

/// `gtunnel` run with `input` on its standard input, which is how a person
/// answers the questions it asks.
fn run_answering(h: &Harness, args: &[&str], input: &str) -> std::process::Output {
    use std::io::Write;
    let mut child = h
        .command(args, &[])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("run gtunnel");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(input.as_bytes())
        .expect("answer");
    child.wait_with_output().expect("gtunnel ends")
}

async fn two_dns_zones() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("{PROJECT}/managedZones")))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"managedZones": [
                {"name": "example-zone", "dnsName": "example.com."},
                {"name": "example-org-zone", "dnsName": "example.org."},
            ]})),
        )
        .mount(&server)
        .await;
    server
}

#[tokio::test(flavor = "multi_thread")]
async fn the_second_listed_dns_zone_can_be_chosen_by_its_number() {
    let server = two_dns_zones().await;
    let h = harness(&server, CONFIG);
    // The zone, then the answer to "Create it?"
    let out = run_answering(&h, &["relay", "up"], "2\nn\n");
    let stdout = ok(&out);
    assert!(stdout.contains("Cancelled"), "{stdout}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dns_zone_number_outside_the_list_is_refused_by_name() {
    let server = two_dns_zones().await;
    let h = harness(&server, CONFIG);
    for choice in ["0", "3"] {
        let out = run_answering(&h, &["relay", "up"], &format!("{choice}\n"));
        assert_eq!(
            out.status.code(),
            Some(1),
            "{choice}: {}",
            text(&out.stderr)
        );
        let stderr = text(&out.stderr);
        assert!(
            stderr.contains(&format!("'{choice}' is not one of the listed numbers")),
            "{stderr}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_single_dns_zone_is_taken_without_a_question() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("{PROJECT}/managedZones")))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"managedZones": [{"name": "example-zone", "dnsName": "example.com."}]}),
        ))
        .mount(&server)
        .await;
    let h = harness(&server, CONFIG);
    let stdout = ok(&run_answering(&h, &["relay", "up"], "n\n"));
    assert!(!stdout.contains("Cloud DNS managed zones"), "{stdout}");
    assert!(stdout.contains("Cancelled"), "{stdout}");
}

/// A project where everything a domain needs already exists, for `domains add`
async fn domain_server() -> MockServer {
    let server = two_dns_zones().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "name": "existing",
            "fingerprint": "fp-1",
            "managed": {"state": "ACTIVE"},
            "dnsResourceRecord": {
                "name": "_acme-challenge.example.org.",
                "type": "CNAME",
                "data": "abc.authorize.certificatemanager.goog."
            },
            "rrsets": [{
                "name": "_acme-challenge.example.org.",
                "type": "CNAME",
                "ttl": 300,
                "rrdatas": ["abc.authorize.certificatemanager.goog."]
            }]
        })))
        .mount(&server)
        .await;
    for verb in ["POST", "PATCH"] {
        Mock::given(method(verb))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"name": "op-1", "status": "DONE"})),
            )
            .mount(&server)
            .await;
    }
    server
}

fn registered_domains(h: &Harness) -> Vec<String> {
    let config = std::fs::read_to_string(h.config_path("config.toml")).unwrap();
    config
        .lines()
        .filter_map(|l| l.strip_prefix("domain = "))
        .map(|d| d.trim_matches('"').to_string())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn adding_a_domain_registers_it_once_however_often_it_is_added() {
    let server = domain_server().await;
    let h = harness(&server, RELAY);
    assert_eq!(registered_domains(&h), ["example.com", "example.org"]);
    let stdout = ok(&h.run(&["domains", "add", "example-org-zone"]));
    assert!(stdout.contains("Domain example.org registered"), "{stdout}");
    assert_eq!(registered_domains(&h), ["example.com", "example.org"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn adding_a_new_domain_puts_it_beside_the_ones_already_there() {
    let server = domain_server().await;
    let only_com = RELAY
        .split("[[accounts.expose.domains]]\ndomain = \"example.org\"")
        .next()
        .unwrap();
    let h = harness(&server, only_com);
    assert_eq!(registered_domains(&h), ["example.com"]);
    ok(&h.run(&["domains", "add", "example-org-zone"]));
    assert_eq!(registered_domains(&h), ["example.com", "example.org"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn relay_down_asks_first_and_keeps_the_relay() {
    let server = MockServer::start().await;
    let h = harness(&server, RELAY);
    let stdout = ok(&h.run(&["relay", "down"]));
    assert!(stdout.contains("Cancelled"), "{stdout}");
    let config = std::fs::read_to_string(h.config_path("config.toml")).unwrap();
    assert!(config.contains("[accounts.expose]"), "{config}");
}

#[tokio::test(flavor = "multi_thread")]
async fn domains_lists_every_domain_and_stars_the_default() {
    let server = MockServer::start().await;
    let h = harness(&server, RELAY);
    let stdout = ok(&h.run(&["domains"]));
    let line = |domain: &str| {
        stdout
            .lines()
            .find(|l| l.contains(domain))
            .unwrap_or_else(|| panic!("no {domain} in:\n{stdout}"))
            .to_string()
    };
    let com = line("example.com");
    assert!(com.starts_with("* example.com"), "{stdout}");
    assert!(com.contains("zone=example-zone"), "{stdout}");
    let org = line("example.org");
    assert!(org.starts_with("  example.org"), "{stdout}");
    assert!(org.contains("zone=example-org-zone"), "{stdout}");
}

#[tokio::test(flavor = "multi_thread")]
async fn setting_an_unregistered_default_domain_is_refused() {
    let server = MockServer::start().await;
    let h = harness(&server, RELAY);
    let out = h.run(&["domains", "default", "nope.example.net"]);
    assert_ne!(out.status.code(), Some(0), "{}", text(&out.stdout));
    assert!(
        text(&out.stderr).contains("gtunnel domains add"),
        "{}",
        text(&out.stderr)
    );
    let config = std::fs::read_to_string(h.config_path("config.toml")).unwrap();
    assert!(
        config.contains("default_domain = \"example.com\""),
        "{config}"
    );
    assert!(!config.contains("nope.example.net"), "{config}");
}

#[tokio::test(flavor = "multi_thread")]
async fn setting_a_registered_default_domain_saves_it() {
    let server = MockServer::start().await;
    let h = harness(&server, RELAY);
    ok(&h.run(&["domains", "default", "example.org"]));
    let config = std::fs::read_to_string(h.config_path("config.toml")).unwrap();
    assert!(
        config.contains("default_domain = \"example.org\""),
        "{config}"
    );
}
