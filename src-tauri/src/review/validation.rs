//! IPC input rules for the recognition queue and candidate review.
use super::{ACTIVITY_EVENTS, EDITABLE_FIELDS, REVIEW_STATES};
use crate::envelope::{
    is_uuid_v4, mutation_rule, rule, safe_integer, AppError, ChannelRule, MAX_SAFE_INTEGER,
};
use crate::recognition::{IMPORT_PROMPT, JOB_STATES, NOTICE_VERSION};
use serde_json::Value;
use std::collections::HashSet;

pub(crate) fn channel_rule(channel: &str, input: &Value) -> Option<ChannelRule> {
    Some(match channel {
        "skeleton.mockRecognition" => rule(true, &["scenario"]),
        "recognition.start" => mutation_rule(&[
            "images",
            "provider",
            "promptVersion",
            "uploadConsent",
            "forceNew",
            "reason",
        ]),
        "recognition.cancel" => mutation_rule(&["jobId", "expectedVersion"]),
        "recognition.retry" | "recognition.resume" => mutation_rule(&[
            "jobId",
            "expectedVersion",
            "possibleChargeAccepted",
            "uploadConsent",
        ]),
        "recognition.status" => rule(false, &["jobId", "statusFilter", "page"]),
        "candidate.list" => ChannelRule {
            optional_keys: &["reviewStates"],
            ..rule(false, &["jobId", "page"])
        },
        "candidate.delete" | "candidate.restore" => mutation_rule(&["id", "expectedVersion"]),
        "candidate.reject" => mutation_rule(&["id", "expectedVersion", "reason"]),
        "candidate.update" => ChannelRule {
            optional_keys: &[
                "patch",
                "duplicateResolution",
                "reviewDigest",
                "warningCode",
                "field",
            ],
            ..mutation_rule(&["id", "expectedVersion", "action", "reason"])
        },
        "candidate.approve" => ChannelRule {
            optional_keys: &[
                "id",
                "expectedVersion",
                "confirmation",
                "items",
                "previewToken",
            ],
            require_mutation_id: matches!(input["mode"].as_str(), Some("single" | "commit")),
            ..rule(false, &["mode"])
        },
        "review.activity" => rule(false, &["jobId", "event"]),
        "review.metrics" => rule(false, &["jobId"]),
        _ => return None,
    })
}

fn exact_keys(value: &Value, keys: &[&str]) -> bool {
    value
        .as_object()
        .is_some_and(|o| o.len() == keys.len() && keys.iter().all(|k| o.contains_key(*k)))
}

fn uuid_value(value: &Value) -> bool {
    value.as_str().is_some_and(is_uuid_v4)
}

fn hash_value(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| matches!(b,b'0'..=b'9'|b'a'..=b'f')))
}

fn wire_text(value: &Value, max: usize) -> bool {
    value
        .as_str()
        .is_some_and(|s| s.encode_utf16().count() <= max)
}

fn enum_value(value: &Value, allowed: &[&str]) -> bool {
    value.as_str().is_some_and(|s| allowed.contains(&s))
}

fn enum_array(value: &Value, allowed: &[&str]) -> bool {
    value.as_array().is_some_and(|items| {
        items.len() <= allowed.len() && items.iter().all(|v| enum_value(v, allowed))
    })
}

fn job_version(input: &Value) -> bool {
    uuid_value(&input["jobId"])
        && safe_integer(&input["expectedVersion"], 1, 2_147_483_646).is_some()
}

fn candidate_version(input: &Value) -> bool {
    uuid_value(&input["id"]) && safe_integer(&input["expectedVersion"], 1, 2_147_483_647).is_some()
}

fn upload_consent(value: &Value) -> bool {
    exact_keys(value, &["preparedHash", "confirmed", "noticeVersion"])
        && hash_value(&value["preparedHash"])
        && value["confirmed"] == true
        && value["noticeVersion"] == NOTICE_VERSION
}

fn valid_start(input: &Value) -> bool {
    let (Some(images), Some(consents)) = (
        input["images"].as_array(),
        input["uploadConsent"].as_array(),
    ) else {
        return false;
    };
    (1..=20).contains(&images.len())
        && images.iter().all(|item| {
            exact_keys(item, &["imageAssetId", "preparedHash"])
                && uuid_value(&item["imageAssetId"])
                && hash_value(&item["preparedHash"])
        })
        && consents.len() == images.len()
        && consents.iter().all(upload_consent)
        && enum_value(&input["provider"], &["mock", "deepseek"])
        && input["promptVersion"] == IMPORT_PROMPT
        && input["forceNew"].is_boolean()
        && (input["reason"].is_null()
            || (wire_text(&input["reason"], 500)
                && input["reason"].as_str().is_some_and(|s| {
                    !s.trim_matches(|c: char| {
                        (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}'
                    })
                    .is_empty()
                })))
        && (input["forceNew"] != true || !input["reason"].is_null())
}

fn valid_page(page: &Value) -> bool {
    exact_keys(page, &["limit", "cursor"])
        && safe_integer(&page["limit"], 1, 100).is_some()
        && (page["cursor"].is_null() || wire_text(&page["cursor"], 2048))
}

fn valid_patch(patch: &Value) -> bool {
    patch.as_object().is_some_and(|o| {
        !o.is_empty()
            && o.iter().all(|(k, v)| {
                EDITABLE_FIELDS.contains(&k.as_str())
                    && if v.is_null() {
                        k != "timePrecision"
                    } else {
                        match k.as_str() {
                            "amountFen" => {
                                safe_integer(v, -MAX_SAFE_INTEGER, MAX_SAFE_INTEGER).is_some()
                            }
                            "timePrecision" => enum_value(v, &["unknown", "date", "minute"]),
                            "transactionKind" => enum_value(
                                v,
                                &[
                                    "expense", "refund", "transfer", "income", "failed", "closed",
                                ],
                            ),
                            "amountBasis" => enum_value(v, &["paid_total", "line_payment"]),
                            "groupKey" => v.as_str().is_some_and(|s| {
                                (1..=64).contains(&s.len())
                                    && s.bytes().all(|b| (0x21..=0x7e).contains(&b))
                            }),
                            _ => wire_text(v, 100),
                        }
                    }
            })
    })
}

fn valid_update(input: &Value) -> bool {
    if !candidate_version(input)
        || crate::ledger::store::review_text(&input["reason"], 500).is_err()
    {
        return false;
    }
    let mut keys = vec!["id", "expectedVersion", "reason", "action"];
    let valid = match input["action"].as_str() {
        Some("edit") => {
            keys.push("patch");
            valid_patch(&input["patch"])
        }
        Some("reopen") => true,
        Some("resolve_duplicate") => {
            keys.extend(["duplicateResolution", "reviewDigest"]);
            enum_value(&input["duplicateResolution"], &["distinct", "duplicate"])
                && hash_value(&input["reviewDigest"])
        }
        Some("resolve_warning") => {
            keys.extend(["warningCode", "field", "reviewDigest"]);
            wire_text(&input["warningCode"], 64)
                && (input["field"].is_null() || wire_text(&input["field"], 64))
                && hash_value(&input["reviewDigest"])
        }
        _ => false,
    };
    valid && exact_keys(input, &keys)
}

fn valid_approval_item(input: &Value, keys: &[&str]) -> bool {
    let confirm = &input["confirmation"];
    exact_keys(input, keys)
        && candidate_version(input)
        && exact_keys(
            confirm,
            &[
                "amount",
                "date",
                "name",
                "category",
                "confirmedVersion",
                "reviewDigest",
            ],
        )
        && ["amount", "date", "name", "category"]
            .into_iter()
            .all(|key| confirm[key].is_boolean())
        && safe_integer(&confirm["confirmedVersion"], 1, 2_147_483_647).is_some()
        && hash_value(&confirm["reviewDigest"])
}

fn valid_approval(input: &Value) -> bool {
    match input["mode"].as_str() {
        Some("single") => {
            valid_approval_item(input, &["mode", "id", "expectedVersion", "confirmation"])
        }
        Some("commit") => {
            exact_keys(input, &["mode", "previewToken"])
                && wire_text(&input["previewToken"], 200_000)
        }
        Some("preview") => {
            exact_keys(input, &["mode", "items"])
                && input["items"].as_array().is_some_and(|items| {
                    let mut seen = HashSet::new();
                    (1..=100).contains(&items.len())
                        && items.iter().all(|item| {
                            valid_approval_item(item, &["id", "expectedVersion", "confirmation"])
                                && seen.insert(item["id"].as_str())
                        })
                })
        }
        _ => false,
    }
}

pub(crate) fn validate_payload(channel: &str, input: &Value) -> Result<(), AppError> {
    let job_or_null = || input["jobId"].is_null() || uuid_value(&input["jobId"]);
    let valid = match channel {
        "skeleton.mockRecognition" => return Ok(()),
        "recognition.start" => valid_start(input),
        "recognition.cancel" => job_version(input),
        "recognition.retry" | "recognition.resume" => {
            job_version(input)
                && input["possibleChargeAccepted"] == true
                && upload_consent(&input["uploadConsent"])
        }
        "recognition.status" => {
            job_or_null()
                && valid_page(&input["page"])
                && enum_array(&input["statusFilter"], JOB_STATES)
        }
        "candidate.list" => {
            job_or_null()
                && valid_page(&input["page"])
                && input
                    .get("reviewStates")
                    .is_none_or(|states| enum_array(states, REVIEW_STATES))
        }
        "candidate.delete" | "candidate.restore" => candidate_version(input),
        "candidate.reject" => {
            candidate_version(input)
                && crate::ledger::store::review_text(&input["reason"], 500).is_ok()
        }
        "candidate.update" => valid_update(input),
        "candidate.approve" => valid_approval(input),
        "review.activity" => {
            uuid_value(&input["jobId"]) && enum_value(&input["event"], ACTIVITY_EVENTS)
        }
        "review.metrics" => job_or_null(),
        _ => false,
    };
    if valid {
        return Ok(());
    }
    let issue = if channel.starts_with("review.") {
        "INVALID_MAINTENANCE_INPUT"
    } else if channel.starts_with("recognition.") || channel == "candidate.list" {
        "INVALID_IMPORT_INPUT"
    } else {
        "INVALID_REVIEW_INPUT"
    };
    Err(AppError::new("PAYLOAD_INVALID").with_field("payload", issue))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::envelope::{validate_request, CONTRACT_VERSION};
    use serde_json::json;

    #[test]
    fn shared_review_inputs_match_wire_rules_and_errors() {
        const ID: &str = "12345678-1234-4234-8234-123456789abc";
        let cases: Vec<Value> =
            serde_json::from_str(include_str!("../../../tests/fixtures/review-inputs.json"))
                .unwrap();
        for case in cases {
            let channel = case["channel"].as_str().unwrap();
            let payload = &case["payload"];
            let spec = channel_rule(channel, payload).unwrap();
            assert_eq!(spec.require_mutation_id, case["mutation"], "{case}");
            assert!(!spec.allow_null_epoch);
            let mut request = json!({
                "contractVersion": CONTRACT_VERSION, "requestId": ID,
                "dataEpoch": ID, "payload": payload
            });
            if spec.require_mutation_id {
                let missing = validate_request(&spec, &request, Some(ID)).unwrap_err();
                assert_eq!(
                    missing.to_payload().field_errors[0].code,
                    "MUTATION_ID_REQUIRED"
                );
                request["mutationId"] = json!(ID);
            }
            validate_request(&spec, &request, Some(ID)).unwrap();
            let result = validate_payload(channel, payload);
            if case["error"].is_null() {
                result.unwrap();
            } else {
                let error = result.unwrap_err().to_payload();
                assert_eq!(error.code, "PAYLOAD_INVALID");
                assert_eq!(error.field_errors.len(), 1);
                assert_eq!(error.field_errors[0].path, "payload");
                assert_eq!(error.field_errors[0].code, case["error"], "{case}");
            }
        }
    }
}
