//! Asking the person before a public expose.
//!
//! An agent that can publish a service can publish it to the internet, and the
//! MCP default is private for that reason. When an agent does ask for public,
//! the client that holds the person is the one who can say yes, so the server
//! asks through `elicitation/create` before it creates anything. The answer is
//! judged strictly: only an explicit accept carrying `confirm: true` is a yes,
//! because every other reply, including silence, must leave the world as it was.

use serde_json::{json, Value};

use super::protocol::ToolCallResult;
use super::session::Unanswered;
use crate::commands::expose::ExposeRequest;
use crate::expose::naming::hostname_for;

/// Names the question in the MRTR retry of the stateless era, so both eras
/// answer to one key.
pub const KEY: &str = "confirm_public";

/// No `mode`: it is unknown in 2025-06-18 and optional afterwards, so leaving
/// it out is the one spelling every revision accepts.
pub fn elicit_params(name: &str, url: &str) -> Value {
    json!({
        "message": format!("Expose {name} publicly at {url}? Anyone on the internet can reach it."),
        "requestedSchema": {
            "type": "object",
            "properties": {
                "confirm": {
                    "type": "boolean",
                    "title": "Expose publicly",
                    "description": "Anyone with the URL can reach this tunnel",
                    "default": false,
                },
            },
            "required": ["confirm"],
        },
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Yes,
    No(&'static str),
}

pub fn judge(reply: Result<&Value, &Unanswered>) -> Answer {
    match reply {
        Err(Unanswered::Closed) => Answer::No("the client went away"),
        Err(Unanswered::Error(_)) => Answer::No("the client answered with an error"),
        Ok(result) => match result.get("action").and_then(Value::as_str) {
            Some("decline") => Answer::No("the person declined"),
            Some("cancel") => Answer::No("the person cancelled"),
            Some("accept")
                if result.pointer("/content/confirm").and_then(Value::as_bool) == Some(true) =>
            {
                Answer::Yes
            }
            _ => Answer::No("the person did not confirm"),
        },
    }
}

/// A usage error, like every other refusal the caller can fix by asking again.
pub fn refusal(reason: &str) -> ToolCallResult {
    ToolCallResult::failure(
        &crate::error::GtunnelError::usage(format!("Not exposed: {reason}. Nothing was created."))
            .into(),
    )
}

/// The URL the expose will report, computed without touching tunnels.toml or
/// GCP, so the question and the result cannot disagree. `None` when the expose
/// would fail before building anything (bad name or target, no relay, bad
/// domain): then there is nothing to confirm and the expose itself says why.
pub fn public_url(account: Option<&str>, req: &ExposeRequest<'_>) -> Option<String> {
    crate::state::validate_tunnel_name(req.name).ok()?;
    crate::tunnel::normalize_local_target(req.target).ok()?;
    let (_, acct) = crate::commands::resolve(account).ok()?;
    let domain = acct.expose.as_ref()?.domain(req.domain).ok()?;
    Some(format!(
        "https://{}",
        hostname_for(req.name, &domain.domain)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::session::Unanswered;
    use serde_json::json;

    fn verdict(reply: Result<serde_json::Value, Unanswered>) -> Answer {
        judge(reply.as_ref())
    }

    #[test]
    fn only_an_accepted_true_confirms() {
        let accepted = |confirm: serde_json::Value| {
            Ok(json!({"action": "accept", "content": {"confirm": confirm}}))
        };
        assert_eq!(verdict(accepted(json!(true))), Answer::Yes);

        let cases = [
            (Ok(json!({"action": "decline"})), "the person declined"),
            (Ok(json!({"action": "cancel"})), "the person cancelled"),
            (accepted(json!(false)), "the person did not confirm"),
            // A string "true" is not a boolean: a wrong guess publishes a service
            (accepted(json!("true")), "the person did not confirm"),
            (
                Ok(json!({"action": "accept"})),
                "the person did not confirm",
            ),
            (
                Ok(json!({"action": "accept", "content": {}})),
                "the person did not confirm",
            ),
            (
                Ok(json!({"content": {"confirm": true}})),
                "the person did not confirm",
            ),
            (
                Err(Unanswered::Error(json!({"code": -32601}))),
                "the client answered with an error",
            ),
            (Err(Unanswered::Closed), "the client went away"),
        ];
        for (reply, reason) in cases {
            let shown = format!("{reply:?}");
            assert_eq!(verdict(reply), Answer::No(reason), "{shown}");
        }
    }

    #[test]
    fn the_elicitation_params_conform_to_the_spec_shape() {
        let params = elicit_params("web", "https://web.example.com");
        assert!(params.get("mode").is_none(), "{params}");
        assert_eq!(
            params["message"],
            "Expose web publicly at https://web.example.com? Anyone on the internet can reach it."
        );
        // The shape 2025-06-18 pins: a string message and a flat object schema
        // whose every property is a primitive
        let pinned = json!({
            "type": "object",
            "required": ["message", "requestedSchema"],
            "additionalProperties": false,
            "properties": {
                "message": {"type": "string"},
                "requestedSchema": {
                    "type": "object",
                    "required": ["type", "properties"],
                    "properties": {
                        "type": {"const": "object"},
                        "required": {"type": "array", "items": {"type": "string"}},
                        "properties": {
                            "type": "object",
                            "additionalProperties": {
                                "type": "object",
                                "required": ["type"],
                                "properties": {
                                    "type": {"enum": ["boolean", "string", "number", "integer"]}
                                }
                            }
                        }
                    }
                }
            }
        });
        let validator = jsonschema::validator_for(&pinned).unwrap();
        let errors: Vec<String> = validator
            .iter_errors(&params)
            .map(|e| e.to_string())
            .collect();
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn the_refusal_names_the_reason_and_says_nothing_was_created() {
        let result = refusal("the person declined");
        assert_eq!(result.is_error, Some(true));
        assert_eq!(
            result.content[0].text,
            "Not exposed: the person declined. Nothing was created."
        );
        assert_eq!(result.structured_content.unwrap()["error"]["kind"], "usage");
    }
}
