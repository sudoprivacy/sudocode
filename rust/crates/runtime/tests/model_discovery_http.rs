//! Discovery over real HTTP, including persistence and concurrent route scopes.

use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::{routing::get, Json, Router};
use runtime::model_capabilities::AnthropicThinkingMode;
use runtime::model_discovery::{DiscoverySource, ModelCatalog};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

type DiscoveryCall = (String, BTreeMap<String, String>);

#[derive(Clone)]
struct Fixture {
    body: Arc<Mutex<Value>>,
    calls: Arc<Mutex<Vec<DiscoveryCall>>>,
}

async fn models(
    State(state): State<Fixture>,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
) -> Json<Value> {
    let key = headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    state
        .calls
        .lock()
        .unwrap()
        .push((key.to_owned(), query.clone()));
    if key == "second-key" {
        return Json(json!({"data":[{"id":"second-account-only"}]}));
    }
    if query.contains_key("after_id") {
        return Json(json!({"data":[{"id":"second-page-only"}],"has_more":false}));
    }
    Json(state.body.lock().unwrap().clone())
}

#[tokio::test]
async fn discovery_refreshes_live_limits_and_isolates_endpoint_and_key() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let state = Fixture {
        body: Arc::new(Mutex::new(json!({"data":[{
            "id":"claude-unseen-2040","max_input_tokens":1_234_567,"max_tokens":98765,
            "anthropic_thinking_mode":"adaptive_always",
            "capabilities":{"image_input":{"supported":false}}
        }],"has_more":true,"last_id":"claude-unseen-2040"}))),
        calls: Arc::new(Mutex::new(Vec::new())),
    };
    let app = Router::new()
        .route("/v1/models", get(models))
        .with_state(state.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let home = std::env::temp_dir().join(format!(
        "scode-model-discovery-{}-{}",
        std::process::id(),
        address.port()
    ));
    let source = DiscoverySource {
        models_url: format!("http://{address}/v1/models?limit=2"),
        headers: BTreeMap::from([("x-api-key".into(), "first-key".into())]),
    };
    let first = ModelCatalog::open(&home, source.clone());
    let same = ModelCatalog::open(&home, source.clone());
    let second = ModelCatalog::open(
        &home,
        DiscoverySource {
            headers: BTreeMap::from([("x-api-key".into(), "second-key".into())]),
            ..source.clone()
        },
    );
    let other_endpoint = ModelCatalog::open(
        &home,
        DiscoverySource {
            models_url: format!("http://{address}/other/models"),
            ..source
        },
    );
    assert_eq!(first.model_ids(), [] as [std::string::String; 0]);
    first.refresh(true).await.unwrap();
    assert_eq!(
        same.model_ids(),
        vec!["claude-unseen-2040", "second-page-only"]
    );
    assert_eq!(other_endpoint.model_ids(), [] as [std::string::String; 0]);
    assert_eq!(second.model_ids(), [] as [std::string::String; 0]);
    second.refresh(true).await.unwrap();
    assert_eq!(second.model_ids(), vec!["second-account-only"]);
    let calls = state.calls.lock().unwrap().clone();
    assert_eq!(calls[1].0, "first-key");
    assert_eq!(calls[1].1.get("limit").unwrap(), "2");
    assert_eq!(calls[1].1.get("after_id").unwrap(), "claude-unseen-2040");
    assert_catalog_scopes(&first, &second).await;
    *state.body.lock().unwrap() = json!({"data":[{"id":"partial"}],"has_more":true});
    assert!(first.refresh(true).await.is_err());
    assert_eq!(
        same.model_ids(),
        vec!["claude-unseen-2040", "second-page-only"]
    );
    // A model the gateway lists *without* token metadata. The limits must come
    // from the bundled table when it curates the model, and from `default` when
    // it does not -- never from a per-model copy of `default`, which is what
    // made a fabricated window indistinguishable from a documented one.
    // `claude-opus-5-5` is the live shape: sudorouter returns only its id and
    // `supported_endpoint_types`.
    *state.body.lock().unwrap() = json!({"data":[
        {"id":"claude-opus-5-5","supported_endpoint_types":["anthropic"]},
        {"id":"claude-opus-5-6","max_output_tokens":100_000},
        {"id":"vendor/claude-opus-5-6","max_output_tokens":8192},
        {"id":"vendor/claude-sonnet-5-6","anthropic_thinking_mode":"future_mode"},
        {"id":"gateway-only-model","supported_endpoint_types":["openai"],
         "anthropic_thinking_mode":"unknown"}
    ]});
    first.refresh(true).await.unwrap();
    assert_gateway_fallback_limits(&same).await;
    assert_prefixed_route_limits(&same).await;

    *state.body.lock().unwrap() = json!({"data":[{"id":"claude-unseen-2040","context_window":2_000_000,"max_output_tokens":100_000}]});
    first.refresh(true).await.unwrap();
    assert_eq!(same.model_ids(), vec!["claude-unseen-2040"]);
    same.scope(async {
        assert_eq!(
            runtime::model_capabilities::context_window_or_default("claude-unseen-2040"),
            2_000_000
        );
    })
    .await;
    let disk = std::fs::read_dir(home.join("cache/model-catalogs"))
        .unwrap()
        .map(|file| std::fs::read_to_string(file.unwrap().path()).unwrap())
        .collect::<String>();
    assert!(!disk.contains("first-key"));
    assert!(!disk.contains(&address.to_string()));
    *state.body.lock().unwrap() = json!({"data":[]});
    first.refresh(true).await.unwrap();
    assert_eq!(same.model_ids(), [] as [std::string::String; 0]);
    assert_eq!(second.model_ids(), vec!["second-account-only"]);
    server.abort();
    std::fs::remove_dir_all(&home).unwrap();
}

#[tokio::test]
async fn discovery_reuses_the_route_client_and_survives_a_refresh_runtime_exit() {
    use axum::extract::ConnectInfo;
    use std::net::SocketAddr;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/models",
        get(|ConnectInfo(peer): ConnectInfo<SocketAddr>| async move {
            Json(json!({"data":[{"id":format!("peer-{}", peer.port())}]}))
        }),
    );
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let home = tempfile::tempdir().unwrap();
    let catalog = |key: &str| {
        ModelCatalog::open(
            home.path(),
            DiscoverySource {
                models_url: format!("http://{address}/v1/models"),
                headers: BTreeMap::from([("x-api-key".into(), key.into())]),
            },
        )
    };
    let first = catalog("first");
    let other = catalog("second");
    let shared = catalog("first");
    // Background refresh owns a short-lived runtime. Check keep-alive while
    // it lives, then use the same catalog from a different runtime.
    tokio::task::spawn_blocking(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            shared.refresh(true).await.unwrap();
            let ids = shared.model_ids();
            shared.refresh(true).await.unwrap();
            assert_eq!(shared.model_ids(), ids, "refresh opened a new connection");
            other.refresh(true).await.unwrap();
            assert_ne!(other.model_ids(), ids, "different keys shared a connection");
        });
    })
    .await
    .unwrap();
    first.refresh(true).await.unwrap();
    assert_eq!(first.model_ids().len(), 1);
    server.abort();
}

async fn assert_catalog_scopes(first: &ModelCatalog, second: &ModelCatalog) {
    first
        .scope(async {
            let cap = runtime::model_capabilities::lookup("claude-unseen-2040").unwrap();
            assert_eq!(cap.context_window, Some(1_234_567));
            assert_eq!(cap.max_output_tokens, Some(98765));
            assert_eq!(cap.vision_supported, Some(false));
            assert_eq!(
                cap.anthropic_thinking_mode,
                Some(AnthropicThinkingMode::AdaptiveAlways)
            );
            assert_eq!(
                runtime::model_capabilities::anthropic_thinking_mode("claude-unseen-2040"),
                AnthropicThinkingMode::AdaptiveAlways
            );
        })
        .await;
    // Yield two different routes on the same worker. Neither may leave its
    // catalog active while suspended, or borrow the other account's IDs.
    tokio::join!(
        first.scope(async {
            tokio::task::yield_now().await;
            assert!(
                runtime::model_capabilities::all_model_ids().contains(&"claude-unseen-2040".into())
            );
            assert!(!runtime::model_capabilities::all_model_ids()
                .contains(&"second-account-only".into()));
        }),
        second.scope(async {
            tokio::task::yield_now().await;
            assert_eq!(
                runtime::model_capabilities::all_model_ids(),
                vec!["second-account-only"]
            );
        })
    );
}

async fn assert_prefixed_route_limits(catalog: &ModelCatalog) {
    use runtime::model_capabilities::{context_window_or_default, request_max_output_tokens};
    catalog
        .scope(async {
            assert_eq!(request_max_output_tokens("claude-opus-5-6"), 100_000);
            assert_eq!(request_max_output_tokens("vendor/CLAUDE-OPUS-5-6"), 8192);
            assert_eq!(
                context_window_or_default("vendor/claude-opus-5-6"),
                1_000_000
            );
            let sonnet = runtime::model_capabilities::lookup("vendor/claude-sonnet-5-6").unwrap();
            assert_eq!(
                sonnet.anthropic_thinking_mode,
                Some(AnthropicThinkingMode::AdaptiveAlways)
            );
            assert_eq!(sonnet.max_output_tokens, Some(128_000));
        })
        .await;
}

async fn assert_gateway_fallback_limits(catalog: &ModelCatalog) {
    catalog
        .scope(async {
            let curated = runtime::model_capabilities::lookup("claude-opus-5-5")
                .expect("a listed model must resolve");
            assert_eq!(
                curated.context_window,
                Some(1_000_000),
                "an undocumented but curated model takes the binary's number"
            );
            assert_eq!(curated.max_output_tokens, Some(128_000));
            assert_eq!(
                curated.anthropic_thinking_mode,
                Some(AnthropicThinkingMode::AdaptiveAlways)
            );
            let unknown = runtime::model_capabilities::lookup("gateway-only-model")
                .expect("a listed model must resolve");
            assert!(
                unknown.context_window.is_none(),
                "a model nobody curates must carry no window of its own"
            );
            assert_eq!(
                unknown.endpoint_types,
                Some(vec!["openai".to_string()]),
                "what the gateway did say must survive -- it picks the wire format"
            );
            assert_eq!(unknown.anthropic_thinking_mode, None);
        })
        .await;
}
