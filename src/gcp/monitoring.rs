use anyhow::Result;
use serde::Deserialize;
use std::collections::BTreeMap;

use super::GcpClient;

pub const REQUEST_COUNT_METRIC: &str = "loadbalancing.googleapis.com/https/request_count";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LbStats {
    pub total: u64,
    pub by_class: BTreeMap<String, u64>,
}

#[derive(Deserialize)]
struct TimeSeriesResponse {
    #[serde(default, rename = "timeSeries")]
    time_series: Vec<TimeSeries>,
}

#[derive(Deserialize)]
struct TimeSeries {
    #[serde(default)]
    metric: Metric,
    #[serde(default)]
    points: Vec<Point>,
}

#[derive(Deserialize, Default)]
struct Metric {
    #[serde(default)]
    labels: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct Point {
    #[serde(default)]
    value: PointValue,
}

#[derive(Deserialize, Default)]
struct PointValue {
    #[serde(default, rename = "int64Value")]
    int64_value: Option<String>,
    #[serde(default, rename = "doubleValue")]
    double_value: Option<f64>,
}

impl PointValue {
    fn as_u64(&self) -> u64 {
        if let Some(raw) = &self.int64_value {
            return raw.parse().unwrap_or(0);
        }
        self.double_value.map(|v| v.round() as u64).unwrap_or(0)
    }
}

fn rfc3339(time: std::time::SystemTime) -> String {
    let secs = time
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0) as i64;
    // Days since the epoch, converted with the civil-from-days algorithm so no
    // date crate is needed for one timestamp
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        y,
        m,
        d,
        rem / 3_600,
        (rem % 3_600) / 60,
        rem % 60
    )
}

// Request counts for one backend service, grouped by response class, as the
// TUI and `gtunnel list` show them
pub async fn lb_request_stats(
    client: &GcpClient,
    project: &str,
    backend_service: &str,
    minutes: u32,
) -> Result<LbStats> {
    let now = std::time::SystemTime::now();
    let start = now - std::time::Duration::from_secs(u64::from(minutes) * 60);
    let filter = format!(
        "metric.type = \"{REQUEST_COUNT_METRIC}\" AND resource.labels.backend_target_name = \"{backend_service}\""
    );
    let url = format!(
        "{}/projects/{project}/timeSeries",
        client.endpoints.monitoring
    );
    let query = [
        ("filter", filter),
        ("interval.startTime", rfc3339(start)),
        ("interval.endTime", rfc3339(now)),
        (
            "aggregation.alignmentPeriod",
            format!("{}s", u64::from(minutes) * 60),
        ),
        ("aggregation.perSeriesAligner", "ALIGN_SUM".to_string()),
        ("aggregation.crossSeriesReducer", "REDUCE_SUM".to_string()),
        (
            "aggregation.groupByFields",
            "metric.labels.response_code_class".to_string(),
        ),
    ];
    let encoded: Vec<String> = query
        .iter()
        .map(|(k, v)| format!("{k}={}", urlencode(v)))
        .collect();
    let resp: TimeSeriesResponse = client.get(&format!("{url}?{}", encoded.join("&"))).await?;

    let mut stats = LbStats::default();
    for series in resp.time_series {
        let class = series
            .metric
            .labels
            .get("response_code_class")
            .cloned()
            .unwrap_or_else(|| "unknown".to_string());
        let sum: u64 = series.points.iter().map(|p| p.value.as_u64()).sum();
        *stats.by_class.entry(class).or_insert(0) += sum;
        stats.total += sum;
    }
    Ok(stats)
}

fn urlencode(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gcp::GcpClient;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn lb_request_stats_sums_each_response_class() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/projects/p/timeSeries"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "timeSeries": [
                    {
                        "metric": {"labels": {"response_code_class": "200"}},
                        "points": [
                            {"value": {"int64Value": "7"}},
                            {"value": {"doubleValue": 3.0}}
                        ]
                    },
                    {
                        "metric": {"labels": {"response_code_class": "500"}},
                        "points": [{"value": {"int64Value": "2"}}]
                    }
                ]
            })))
            .mount(&server)
            .await;

        let stats = lb_request_stats(&GcpClient::for_mock(&server), "p", "gt-dev-api", 60)
            .await
            .expect("stats");
        assert_eq!(stats.total, 12);
        assert_eq!(stats.by_class.get("200"), Some(&10));
        assert_eq!(stats.by_class.get("500"), Some(&2));
    }

    #[tokio::test]
    async fn lb_request_stats_is_empty_when_there_are_no_series() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;

        let stats = lb_request_stats(&GcpClient::for_mock(&server), "p", "gt-dev-api", 60)
            .await
            .expect("stats");
        assert_eq!(stats.total, 0);
        assert!(stats.by_class.is_empty());
    }

    fn at(secs: u64) -> std::time::SystemTime {
        std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs)
    }

    // Each row crosses a boundary the civil-from-days arithmetic can get
    // wrong: the epoch, the last second of a day, a leap day and the day after,
    // the century that is not a leap year and the one that is, month ends, and
    // a year start. The expected strings are what `date -u -d @N` prints.
    #[test]
    fn rfc3339_prints_the_utc_date_and_time_of_a_moment() {
        let rows: [(u64, &str); 14] = [
            (0, "1970-01-01T00:00:00Z"),
            (86_399, "1970-01-01T23:59:59Z"),
            (86_400, "1970-01-02T00:00:00Z"),
            (3_661, "1970-01-01T01:01:01Z"),
            (951_782_400, "2000-02-29T00:00:00Z"),
            (951_868_800, "2000-03-01T00:00:00Z"),
            (1_078_099_199, "2004-02-29T23:59:59Z"),
            (1_709_164_800, "2024-02-29T00:00:00Z"),
            (1_735_689_599, "2024-12-31T23:59:59Z"),
            (1_735_689_600, "2025-01-01T00:00:00Z"),
            (1_740_787_199, "2025-02-28T23:59:59Z"),
            (1_740_787_200, "2025-03-01T00:00:00Z"),
            (4_102_444_800, "2100-01-01T00:00:00Z"),
            (4_107_542_400, "2100-03-01T00:00:00Z"),
        ];
        for (secs, want) in rows {
            assert_eq!(rfc3339(at(secs)), want, "{secs}");
        }
    }

    #[test]
    fn rfc3339_reads_a_moment_before_the_epoch_as_the_epoch() {
        let before = std::time::UNIX_EPOCH - std::time::Duration::from_secs(5);
        assert_eq!(rfc3339(before), "1970-01-01T00:00:00Z");
    }

    #[test]
    fn urlencode_keeps_unreserved_characters_and_escapes_the_rest() {
        assert_eq!(urlencode("Az09-_.~"), "Az09-_.~");
        assert_eq!(urlencode("a b&c=\"d\""), "a%20b%26c%3D%22d%22");
        assert_eq!(urlencode(""), "");
        assert_eq!(urlencode("\u{e9}"), "%C3%A9");
    }

    // The query is what Monitoring is asked: the window ends now, starts
    // `minutes` earlier, and is aligned over the whole window
    #[tokio::test]
    async fn lb_request_stats_asks_for_the_window_that_just_ended() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/projects/p/timeSeries"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;

        let before = std::time::SystemTime::now();
        lb_request_stats(&GcpClient::for_mock(&server), "p", "gt-dev-api", 15)
            .await
            .expect("stats");
        let after = std::time::SystemTime::now();

        let requests = server.received_requests().await.expect("requests");
        assert_eq!(requests.len(), 1);
        let query: std::collections::HashMap<String, String> = requests[0]
            .url
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        let start = query["interval.startTime"].clone();
        let end = query["interval.endTime"].clone();
        // One clock read makes both stamps, so the window is exactly 15
        // minutes wide, and its end lies between the two reads here
        let secs = |t: std::time::SystemTime| {
            t.duration_since(std::time::UNIX_EPOCH)
                .expect("after the epoch")
                .as_secs()
        };
        let end_secs = (secs(before)..=secs(after))
            .find(|s| rfc3339(at(*s)) == end)
            .expect("the end is a moment between the two reads");
        assert_eq!(start, rfc3339(at(end_secs - 15 * 60)));
        assert_eq!(query["aggregation.alignmentPeriod"], "900s");
        assert_eq!(query["aggregation.perSeriesAligner"], "ALIGN_SUM");
        assert_eq!(query["aggregation.crossSeriesReducer"], "REDUCE_SUM");
        assert_eq!(
            query["aggregation.groupByFields"],
            "metric.labels.response_code_class"
        );
        assert_eq!(
            query["filter"],
            format!(
                "metric.type = \"{REQUEST_COUNT_METRIC}\" AND resource.labels.backend_target_name = \"gt-dev-api\""
            )
        );
    }

    #[tokio::test]
    async fn a_series_without_a_class_label_is_counted_as_unknown() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "timeSeries": [{"points": [{"value": {"doubleValue": 2.6}}]}]
            })))
            .mount(&server)
            .await;

        let stats = lb_request_stats(&GcpClient::for_mock(&server), "p", "gt-dev-api", 5)
            .await
            .expect("stats");
        assert_eq!(stats.by_class.get("unknown"), Some(&3));
        assert_eq!(stats.total, 3);
    }
}
