//! Content-level secret scanning for outbound payloads. Per the design spec, every
//! outbound search query, page fetch, and n8n HTTP payload must be screened for
//! secrets at the content level — path-based redaction is not the only defense. This
//! module is the scanner; callers screen a payload before it leaves the machine and
//! block on any finding.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

/// One detected secret: the detector that fired and where in the payload it was found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretFinding {
    pub kind: String,
    pub location: String,
}

/// The screening verdict for an outbound payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EgressDecision {
    Allow,
    Block { findings: Vec<SecretFinding> },
}

struct Detector {
    kind: &'static str,
    pattern: Regex,
}

static DETECTORS: LazyLock<Vec<Detector>> = LazyLock::new(|| {
    let mut detectors = Vec::new();
    let mut add = |kind: &'static str, pattern: &str| {
        detectors.push(Detector {
            kind,
            pattern: Regex::new(pattern).expect("egress detector pattern is valid"),
        });
    };
    add(
        "pem_private_key",
        r"-----BEGIN (?:RSA |EC |OPENSSH |DSA |PGP )?PRIVATE KEY-----",
    );
    add("aws_access_key_id", r"AKIA[0-9A-Z]{16}");
    add("github_token", r"gh[pousr]_[0-9A-Za-z]{36,}");
    add("slack_token", r"xox[baprs]-[0-9A-Za-z-]{10,}");
    add(
        "assigned_credential",
        r#"(?i)(?:api[_-]?key|secret|token|password|passwd|bearer)\s*[:=]\s*["']?[A-Za-z0-9_\-./+]{8,}"#,
    );
    detectors
});

/// Scan a single string and return the kinds of secret detected in it.
pub fn scan_text(text: &str) -> Vec<String> {
    DETECTORS
        .iter()
        .filter(|detector| detector.pattern.is_match(text))
        .map(|detector| detector.kind.to_owned())
        .collect()
}

/// Recursively scan every string in a JSON payload, recording a JSON-pointer location.
pub fn scan_value(value: &Value) -> Vec<SecretFinding> {
    let mut findings = Vec::new();
    walk(value, String::new(), &mut findings);
    findings
}

fn walk(value: &Value, path: String, findings: &mut Vec<SecretFinding>) {
    match value {
        Value::String(text) => {
            for kind in scan_text(text) {
                findings.push(SecretFinding {
                    kind,
                    location: if path.is_empty() {
                        "/".into()
                    } else {
                        path.clone()
                    },
                });
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                walk(item, format!("{path}/{index}"), findings);
            }
        }
        Value::Object(map) => {
            for (key, item) in map {
                walk(item, format!("{path}/{key}"), findings);
            }
        }
        _ => {}
    }
}

/// Screen an outbound payload, blocking if any secret is detected.
pub fn screen(value: &Value) -> EgressDecision {
    let findings = scan_value(value);
    if findings.is_empty() {
        EgressDecision::Allow
    } else {
        EgressDecision::Block { findings }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn detects_aws_key_and_private_key_and_assignment() {
        assert!(scan_text("AKIAIOSFODNN7EXAMPLE").contains(&"aws_access_key_id".to_string()));
        assert!(
            scan_text("-----BEGIN OPENSSH PRIVATE KEY-----")
                .contains(&"pem_private_key".to_string())
        );
        assert!(scan_text("api_key=abcdef0123456789").contains(&"assigned_credential".to_string()));
    }

    #[test]
    fn clean_text_yields_no_findings() {
        assert!(scan_text("rename the sum function to total").is_empty());
    }

    #[test]
    fn screen_reports_nested_location() {
        let payload = json!({
            "target": "prod",
            "env": { "AWS": "AKIAIOSFODNN7EXAMPLE" }
        });
        match screen(&payload) {
            EgressDecision::Block { findings } => {
                assert_eq!(findings.len(), 1);
                assert_eq!(findings[0].kind, "aws_access_key_id");
                assert_eq!(findings[0].location, "/env/AWS");
            }
            EgressDecision::Allow => panic!("expected a block"),
        }
    }

    #[test]
    fn clean_payload_is_allowed() {
        let payload = json!({"target": "prod", "dry_run": true});
        assert_eq!(screen(&payload), EgressDecision::Allow);
    }
}
