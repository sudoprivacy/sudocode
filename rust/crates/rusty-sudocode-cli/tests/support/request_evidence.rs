//! Correlated wire evidence, independent of terminal fixture support.
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// Return one body per HTTP-accepted request to the selected endpoints, in
/// acceptance order. Status retries can share a wire ID. Stream replay can
/// receive a new one whose start identifies the logical call's captured body.
/// Every retry must preserve that body; every success must have a captured
/// logical request. Callers verify usage and prefix reuse where applicable.
pub fn accepted_requests(log: &Path, endpoints: &[&str]) -> Vec<Value> {
    let events: Vec<Value> = std::fs::read_to_string(log)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let mut bodies = HashMap::new();
    let mut initial_ids = HashMap::new();
    for event in &events {
        let attributes = &event["attributes"];
        let session = event["session_id"].as_str();
        if event["event"] == "request_started" {
            if let Some(initial) = attributes["initial_request_id"].as_str() {
                initial_ids.insert(
                    (session, attributes["request_id"].as_str().unwrap()),
                    initial,
                );
            }
            continue;
        }
        if event["event"] != "request_debug"
            || !(attributes["body"]["messages"].is_array()
                || attributes["body"]["input"].is_array())
            || !endpoints.iter().any(|endpoint| {
                attributes["url"]
                    .as_str()
                    .unwrap()
                    .split('?')
                    .next()
                    .unwrap()
                    .ends_with(endpoint)
            })
        {
            continue;
        }
        let id = attributes["request_id"]
            .as_str()
            .expect("message request has a correlation id");
        if let Some(&body) = bodies.get(&(session, id)) {
            assert_eq!(
                body, &attributes["body"],
                "retry changed a cache-relevant request body: {id}"
            );
        } else {
            bodies.insert((session, id), &attributes["body"]);
        }
    }
    let mut successes = HashSet::new();
    events
        .iter()
        .filter_map(|event| {
            let attributes = &event["attributes"];
            if event["event"] != "request_succeeded"
                || !endpoints
                    .iter()
                    .any(|endpoint| attributes["path"].as_str().unwrap().ends_with(endpoint))
            {
                return None;
            }
            assert!((200..300).contains(&attributes["status"].as_u64().unwrap()));
            let id = attributes["request_id"].as_str().unwrap();
            let session = event["session_id"].as_str();
            assert!(
                successes.insert((session, id, attributes["attempt"].as_u64())),
                "duplicate HTTP success for the same attempt: {id}"
            );
            let initial = initial_ids.get(&(session, id)).copied().unwrap_or(id);
            let body = bodies
                .get(&(session, initial))
                .expect("HTTP success has no captured logical request");
            Some((*body).clone())
        })
        .collect()
}
