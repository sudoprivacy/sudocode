//! Exercise `WebSearch` through the CLI, model tool loop, HTTP request, and PTY output.
mod common;
#[path = "support/wire_requests.rs"]
mod wire_requests;

use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;
use std::time::{Duration, Instant};

use common::TestEnv;
use serde_json::{json, Value};

fn search_server(status: u16, body: Value) -> (String, thread::JoinHandle<Value>) {
    search_gateway(status, body, false, "")
}

fn search_gateway(
    status: u16,
    body: Value,
    repeat: bool,
    headers: &'static str,
) -> (String, thread::JoinHandle<Value>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1/web-search", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let handle = thread::spawn(move || {
        let mut idle = None;
        loop {
            let deadline = Instant::now() + Duration::from_secs(25);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline, "no search request received");
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("accept failed: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut request = Vec::new();
            let (header_end, length) = loop {
                let mut chunk = [0; 4096];
                let n = stream.read(&mut chunk).unwrap();
                assert!(n > 0, "request ended before body");
                request.extend_from_slice(&chunk[..n]);
                if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&request[..end]).to_lowercase();
                    assert!(headers.starts_with("post /v1/web-search "));
                    assert!(headers.contains("authorization: bearer bocha-fixture-key"));
                    let length: usize = headers
                        .lines()
                        .find_map(|line| {
                            line.strip_prefix("content-length:")
                                .map(|v| v.trim().parse().unwrap())
                        })
                        .unwrap();
                    if request.len() >= end + 4 + length {
                        break (end + 4, length);
                    }
                }
            };
            let request: Value =
                serde_json::from_slice(&request[header_end..header_end + length]).unwrap();
            let body = body.to_string();
            if repeat && idle.is_none() {
                // A gateway stops servicing the idle connection. A second request
                // must establish its own socket; there must be no POST replay.
                write!(stream, "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body}", body.len()).unwrap();
                idle = Some(stream);
                continue;
            }
            write!(stream, "HTTP/1.1 {status} private-reason\r\n{headers}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            break request;
        }
    });
    (url, handle)
}

fn configure(env: &TestEnv, url: &str) {
    let path = env.config_home().join("sudocode.json");
    let mut config: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    config["web_search"] = json!({"provider":"bocha", "apiUrl":url, "apiKey":"bocha-fixture-key"});
    std::fs::write(path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
}

#[test]
fn bocha_search_roundtrip() {
    let env = TestEnv::new("bocha-search");
    let server = if env.is_mock() {
        let (url, server) = search_server(
            200,
            json!({"code":200,"data":{"webPages":{"value":[
                {"name":"Rust","url":"https://rust-lang.org/","summary":"bocha-long-summary","snippet":"unused-short-snippet"},
                {"name":"Duplicate","url":"https://rust-lang.org/","summary":"duplicate-must-disappear"},
                {"name":"Book","url":"https://doc.rust-lang.org/book/","summary":" ","snippet":"bocha-fallback-snippet"},
                {"name":"Blocked","url":"https://blocked.rust-lang.org/","summary":"blocked-must-disappear"},
                {"name":"Outside","url":"https://example.com/","summary":"outside-must-disappear"},
                {"name":"No URL","url":"","summary":"empty-url-must-disappear"}
            ]}}}),
        );
        configure(&env, &url);
        Some(server)
    } else {
        let Ok(api_key) = std::env::var("BOCHA_API_KEY") else {
            eprintln!("skipping bocha_search_roundtrip: BOCHA_API_KEY is not set");
            return;
        };
        let path = env.config_home().join("sudocode.json");
        let mut config: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        config["web_search"] = json!({
            "provider":"bocha",
            "apiUrl":"https://api.bocha.cn/v1/web-search",
            "apiKey":api_key
        });
        std::fs::write(path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
        None
    };
    let prompt = env.prompt(
        "Use WebSearch to search for the Rust official website. Include result URLs in your answer.",
        "web_search_roundtrip",
    );
    let mut session = env.spawn_with_env(
        &[
            "--allowedTools",
            "WebSearch",
            "--permission-mode",
            "read-only",
            &prompt,
        ],
        &[
            ("BOCHA_API_KEY", ""),
            ("SUDOCODE_BOCHA_API_URL", ""),
            ("SUDOCODE_WEB_SEARCH_PROVIDER", "bocha"),
        ],
    );
    session.expect("WebSearch").unwrap_or_else(|error| {
        panic!("{error}: {}", common::screen_tail(&session, 6000));
    });
    if env.is_mock() {
        session.expect("search roundtrip error=false").unwrap();
        session.expect("bocha-long-summary").unwrap();
        session.expect("bocha-fallback-snippet").unwrap();
    } else {
        session.expect("rust-lang").unwrap();
    }
    assert_eq!(session.expect_eof().unwrap(), 0);
    if let Some(server) = server {
        let request = server.join().unwrap();
        assert_eq!(request["query"], "Rust official website");
        assert_eq!(request["summary"], true);
        assert_eq!(request["count"], 8);
        assert_eq!(request["include"], "rust-lang.org");
        assert_eq!(request["exclude"], "blocked.rust-lang.org");
        let screen = session.render(common::screen_contents);
        for unwanted in ["must-disappear", "unused-short-snippet"] {
            assert!(
                !screen.contains(unwanted),
                "unexpected search result: {screen}"
            );
        }
        assert_eq!(env.captured_message_count(), 2);
    }
}

#[test]
fn bocha_errors_are_returned_to_model() {
    for (status, body, expected) in [
        (
            403,
            json!({"message":"secret-body-must-not-be-echoed"}),
            "HTTP 403",
        ),
        (200, json!({"code":403}), "unsuccessful or missing code"),
        (200, json!({"code":200}), "missing search data"),
        (
            200,
            json!({"code":200,"data":{"webPages":{}}}),
            "missing webPages.value",
        ),
    ] {
        let env = TestEnv::new("bocha-error");
        if !env.is_mock() {
            return;
        }
        let (url, server) = search_server(status, body);
        configure(&env, &url);
        let prompt = env.prompt("Search the web", "web_search_roundtrip");
        let mut session = env.spawn_with_env(
            &[
                "--allowedTools",
                "WebSearch",
                "--permission-mode",
                "read-only",
                &prompt,
            ],
            &[
                ("BOCHA_API_KEY", ""),
                ("SUDOCODE_BOCHA_API_URL", ""),
                ("SUDOCODE_WEB_SEARCH_PROVIDER", "bocha"),
            ],
        );
        session
            .expect("search roundtrip error=true")
            .unwrap_or_else(|error| {
                panic!("{error}: {}", common::screen_tail(&session, 6000));
            });
        session.expect(expected).unwrap();
        assert_eq!(session.expect_eof().unwrap(), 0);
        server.join().unwrap();
        assert!(!session
            .render(common::screen_contents)
            .contains("secret-body"));
    }
}

#[test]
fn bocha_does_not_reuse_tavily_credentials() {
    let env = TestEnv::new("bocha-missing-key");
    if !env.is_mock() {
        return;
    }
    let path = env.config_home().join("sudocode.json");
    let mut config: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    config["web_search"] = json!({"provider":"tavily", "apiKey":"tavily-secret-must-stay-local"});
    std::fs::write(path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    let prompt = env.prompt("Search the web", "web_search_roundtrip");
    let mut session = env.spawn_with_env(
        &[
            "--allowedTools",
            "WebSearch",
            "--permission-mode",
            "read-only",
            &prompt,
        ],
        &[
            ("SUDOCODE_WEB_SEARCH_PROVIDER", "bocha"),
            ("BOCHA_API_KEY", ""),
        ],
    );
    session.expect("search roundtrip error=true").unwrap();
    session
        .expect("Bocha search requires BOCHA_API_KEY")
        .unwrap();
    assert_eq!(session.expect_eof().unwrap(), 0);
    assert!(!session
        .render(common::screen_contents)
        .contains("tavily-secret"));
}

fn search_tool_result(request: &str, id: &str) -> Value {
    let request: Value = serde_json::from_str(request).unwrap();
    let result = request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| message["content"].as_array().into_iter().flatten())
        .find(|b| b["type"] == "tool_result" && b["tool_use_id"] == id)
        .unwrap_or_else(|| panic!("model did not receive {id}"));
    assert_ne!(result["is_error"], true, "{result}");
    serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
}

fn tavily_roundtrip(
    env: &TestEnv,
    url: &str,
    tools: &str,
    limit: &str,
    prompt: &str,
) -> Vec<String> {
    let prompt = env.prompt(prompt, "web_search_roundtrip");
    run_tavily(env, url, tools, limit, &prompt, "search roundtrip")
}

fn run_tavily(
    env: &TestEnv,
    url: &str,
    tools: &str,
    limit: &str,
    prompt: &str,
    expected: &str,
) -> Vec<String> {
    let mut session = env.spawn_with_env(
        &[
            "--allowedTools",
            tools,
            "--permission-mode",
            "read-only",
            prompt,
        ],
        &[
            ("SUDOCODE_TAVILY_API_KEY", "bocha-fixture-key"),
            ("SUDOCODE_TAVILY_API_URL", url),
            ("SUDOCODE_WEB_SEARCH_PROVIDER", "tavily"),
            ("SUDOCODE_WEB_SEARCH_MAX_RESULTS", limit),
        ],
    );
    session.expect(expected).unwrap_or_else(|error| {
        panic!("{error}: {}", common::screen_tail(&session, 2000));
    });
    assert_eq!(session.expect_eof().unwrap(), 0);
    env.captured_message_bodies()
}

fn search_batch(env: &TestEnv, url: &str, domains: &Value) -> String {
    let calls = json!([{"id":"filtered","name":"WebSearch","input":{
        "query":"documentation","allowed_domains": domains, "blocked_domains":[".ads.Example.org/"]
    }}]);
    let prompt = format!("PARITY_SCENARIO:tool_concurrency TOOL_BATCH:{calls}");
    run_tavily(
        env,
        url,
        "WebSearch",
        "10",
        &prompt,
        "Concurrency batch done.",
    )
    .pop()
    .unwrap()
}

#[test]
fn tavily_filter_request_agrees_with_local_matching() {
    for (domains, allowed, count) in [
        (
            json!(["https://RUST-LANG.org/", "例子.测试."]),
            json!(["rust-lang.org", "xn--fsqu00a.xn--0zwm56d"]),
            2,
        ),
        (json!([]), Value::Null, 3),
    ] {
        let env = TestEnv::new_mock("tavily-domains");
        let sites = [
            "doc.rust-lang.org.",
            "xn--fsqu00a.xn--0zwm56d",
            "other.example.org",
            "ads.example.org",
        ];
        let hits: Vec<_> = sites
            .iter()
            .map(|site| {
                json!({
                    "title":site,"url":format!("https://{site}/"),"score":1,"content":"summary"
                })
            })
            .collect();
        let (url, server) = search_server(200, json!({"results":hits}));
        let response = search_batch(&env, &url, &domains);
        let request = server.join().unwrap();
        assert_eq!(request["include_domains"], allowed);
        assert_eq!(request["exclude_domains"], json!(["ads.example.org"]));
        let output = search_tool_result(&response, "filtered");
        let hits = output["results"][1]["content"].as_array().unwrap();
        assert_eq!(hits.len(), count);
        assert_eq!(hits[1]["title"], sites[1]);
        assert!(!output.to_string().contains("ads.example.org"));
    }
    let env = TestEnv::new_mock("tavily-invalid-domain");
    let response = search_batch(&env, "http://127.0.0.1:1/", &json!(["bad domain"]));
    assert!(response.contains("WebSearch requires valid domain names"));
}

#[test]
fn long_search_results_keep_citations_and_readable_pages() {
    for (count, tools) in [(10, "WebSearch,read_tool_output"), (20, "WebSearch")] {
        let env = TestEnv::new_mock("tavily-long-summaries");
        let snippet = format!("{}tail-marker", "文\n\"\\".repeat(800));
        let results: Vec<_> = (0..count)
            .map(|i| {
                json!({
                    "title":format!("Page {i}"), "url":format!("https://rust-lang.org/{i}"),
                    "content":snippet, "score":1, "raw_content":"needle from the page"
                })
            })
            .collect();
        let (url, server) = search_server(200, json!({"results":results}));
        let requests = tavily_roundtrip(&env, &url, tools, &count.to_string(), "Find sources");
        assert_eq!(server.join().unwrap()["max_results"], count);
        let search = search_tool_result(&requests[1], "toolu_web_search");
        assert!(search.to_string().len() <= 50_000);
        let hits = search["results"][1]["content"].as_array().unwrap();
        assert_eq!(hits.len(), count);
        for (i, hit) in hits.iter().enumerate() {
            assert_eq!(hit["url"], format!("https://rust-lang.org/{i}"));
            let preview = hit["snippet"].as_str().unwrap();
            assert!(
                !preview.is_empty()
                    && snippet.starts_with(preview)
                    && preview.len() < snippet.len()
            );
            assert_eq!(
                hit["bodyRef"].is_string(),
                tools.contains("read_tool_output")
            );
        }
        if tools == "WebSearch" {
            assert!(search.get("fullResultsId").is_none());
            assert!(!search.to_string().contains("read_tool_output"));
            continue;
        }
        let page = search_tool_result(requests.last().unwrap(), "page-window");
        assert_eq!(page["content"], "needle from the page");
        let id = search["fullResultsId"].as_str().unwrap();
        let store = runtime::SessionStore::from_cwd(env.workspace_root()).unwrap();
        let source = store.list_sessions().unwrap().pop().unwrap();
        let mut cli = env.spawn_with_env(
            &["--resume", &source.id, "--permission-mode", "read-only"],
            &[],
        );
        common::expect_input_line_cleared(&cli, env.timeout(), "search session restored");
        let calls = json!([{"id":"summaries","name":"read_tool_output","input":{"id":id,"pattern":"tail-marker"}}]);
        common::run_turn(
            &mut cli,
            &format!("PARITY_SCENARIO:tool_concurrency TOOL_BATCH:{calls}"),
            env.timeout(),
            "read original summaries",
        );
        let requests = env.captured_message_bodies();
        let found = search_tool_result(requests.last().unwrap(), "summaries");
        assert_eq!(found["matches"].as_array().unwrap().len(), count);
        cli.send("/exit\r").unwrap();
        assert_eq!(cli.expect_eof().unwrap(), 0);
    }
}

#[test]
fn oversized_search_metadata_never_produces_partial_urls() {
    let env = TestEnv::new_mock("tavily-large-metadata");
    let long_url = format!("https://rust-lang.org/{}", "a".repeat(51_000));
    let (url, server) = search_server(
        200,
        json!({"results":[
            {"title":"Large URL", "url":long_url, "content":"summary", "score":1},
            {"title":"标题".repeat(10_000), "url":"https://rust-lang.org/last", "content":"summary",
                "score":1, "raw_content":"needle in remaining page"}
        ]}),
    );
    let requests = tavily_roundtrip(
        &env,
        &url,
        "WebSearch,read_tool_output",
        "10",
        "Find sources",
    );
    server.join().unwrap();
    let search = search_tool_result(&requests[1], "toolu_web_search");
    assert!(search.to_string().len() <= 50_000);
    assert_eq!(search["totalResults"], 2);
    assert!(search["fullResultsId"].is_string());
    let hits = search["results"][1]["content"].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["url"], "https://rust-lang.org/last");
    assert!(hits[0]["bodyRef"].is_string());
    assert!(hits[0]["title"].as_str().unwrap().starts_with("标题"));
}

#[test]
fn tavily_source_pages_are_opt_in_and_bounded() {
    let env = TestEnv::new("tavily-source");
    if !env.is_mock() {
        return;
    }
    let snippet = "  原始摘要，含 123 元/吨\n保留上下文  ";
    let body = format!("本文{}", "原".repeat(300)) + "needle逐条核实" + &"下".repeat(48000);
    let mut hits = vec![
        json!({"title":"Blocked","url":"https://blocked.rust-lang.org/","content":"excluded","score":1}),
        json!({"title":"First","url":"https://rust-lang.org/","content":snippet,"score":0.2,
            "site_name":"Rust","rank":2,"date":"2026-06-02","authority":-1,"rerank_score":3,"raw_content":body}),
        json!({"title":"Duplicate","url":"https://rust-lang.org/","content":"duplicate","score":1}),
        json!({"title":"Second","url":"https://rust-lang.org/second","content":"Summary","score":1,"raw_content":"other-page-only"}),
        json!({"title":"None","url":"https://rust-lang.org/none","content":"No text","score":1,"raw_content":null,"bodyRef":"forged"}),
    ];
    hits.extend((4..=11).map(|i|json!({"title":format!("Hit {i}"),"url":format!("https://rust-lang.org/{i}"),"content":"summary","score":1})));
    let (url, server) = search_server(200, json!({"results":hits}));
    let requests = tavily_roundtrip(
        &env,
        &url,
        "WebSearch,read_tool_output",
        "10",
        "Find sources",
    );
    let request = server.join().unwrap();
    assert_eq!(request["max_results"], 10);
    assert_eq!(request["include_domains"], json!(["rust-lang.org"]));
    assert_eq!(request["exclude_domains"], json!(["blocked.rust-lang.org"]));
    let search = search_tool_result(&requests[1], "toolu_web_search");
    let hits = search["results"][1]["content"].as_array().unwrap();
    assert_eq!(hits.len(), 10);
    assert_eq!(hits[9]["title"], "Hit 10");
    assert_eq!(hits[0]["snippet"], snippet);
    assert_eq!(hits[0]["rank"], 2);
    assert_eq!(hits[0]["site_name"], "Rust");
    assert_eq!(hits[0]["date"], "2026-06-02");
    assert_eq!(hits[0]["authority"], -1);
    assert_eq!(hits[0]["rerank_score"], 3.0);
    assert_eq!(hits[0]["bodyTruncated"], true, "{}", hits[0]);
    assert_ne!(hits[0]["bodyRef"], hits[1]["bodyRef"]);
    assert_eq!(hits[2]["bodyAvailable"], false);
    assert!(hits[2].get("bodyRef").is_none());
    assert_eq!(requests[1].matches("原始摘要").count(), 1);
    assert!(!requests[1].contains("本文"));
    assert!(!requests.last().unwrap().contains("other-page-only"));

    let window = search_tool_result(requests.last().unwrap(), "page-window");
    assert_eq!(window["content"], &body[..63]);
    assert_eq!(window["nextOffset"], 63);
    assert_eq!(window["totalBytes"], 131_070);
    let seek = search_tool_result(requests.last().unwrap(), "page-seek");
    assert_eq!(seek["matches"][0]["byteOffset"], 906);
    assert!(seek["matches"][0]["text"]
        .as_str()
        .unwrap()
        .contains("needle逐条核实"));
}

#[test]
fn tavily_search_after_idle_does_not_reuse_closed_gateway_socket() {
    let env = TestEnv::new("tavily-idle");
    if !env.is_mock() {
        return;
    }
    let (url, server) = search_gateway(
        200,
        json!({"results":[
            {"title":"Rust","url":"https://rust-lang.org","content":"still available","score":0.9,"raw_content":"hidden"}
        ]}),
        true,
        "",
    );
    let requests = tavily_roundtrip(&env, &url, "WebSearch", "", "REPEAT_SEARCH");
    let search = search_tool_result(requests.last().unwrap(), "toolu_web_search_again");
    let hit = &search["results"][1]["content"][0];
    assert_eq!(hit["snippet"], "still available");
    assert_eq!(hit["bodyAvailable"], false);
    assert!(hit.get("bodyRef").is_none());
    assert_eq!(server.join().unwrap()["max_results"], 8);
}

#[test]
fn tavily_distinguishes_filtered_results_and_redacts_errors() {
    for (status, body, expected) in [
        (
            200,
            json!({"results":[],"filtered_out":true}),
            "domain filters",
        ),
        (200, json!({"results":[]}), "matched the query"),
        (
            200,
            json!({"results":[{"title":"Summary","url":"https://rust-lang.org/","score":1,"content":"Only a summary","rank":1}]}),
            "bodyAvailable",
        ),
        (
            429,
            json!({"error":"private-token"}),
            "HTTP 429 Too Many Requests (call ID …A1b2C3d4)",
        ),
        (
            502,
            json!({"error":"private-token"}),
            "HTTP 502 Bad Gateway",
        ),
        (
            503,
            json!({"error":"private-token"}),
            "HTTP 503 Service Unavailable",
        ),
    ] {
        let env = TestEnv::new("tavily-filter");
        if !env.is_mock() {
            return;
        }
        let headers = match status {
            429 => "x-litellm-call-id: 9b82df31-c674-45bc-a9f3-8f21A1b2C3d4\r\nx-upstream: private-meta\r\n",
            502 => "x-litellm-call-id: 9b82df31-c674-45bc-a9fZ-8f21deadbeef\r\n",
            _ => "",
        };
        let (url, server) = search_gateway(status, body, false, headers);
        let requests = tavily_roundtrip(&env, &url, "WebSearch", "51", "Search");
        assert_eq!(server.join().unwrap()["max_results"], 8);
        assert!(requests[1].contains(expected));
        if status >= 400 {
            assert_eq!(requests[1].contains("call ID"), status == 429);
            for secret in [
                "private-token",
                "private-reason",
                "private-meta",
                "9b82df31",
                "8f21A1b2",
                "deadbeef",
                &url,
                "bocha-fixture-key",
            ] {
                assert!(!requests[1].contains(secret), "leaked error details");
            }
        }
        if expected == "bodyAvailable" {
            let output = search_tool_result(&requests[1], "toolu_web_search");
            assert_eq!(output["results"][1]["content"][0]["bodyAvailable"], false);
            assert!(!output.to_string().contains("bodyRef"));
        }
    }
}

fn ask_for_page(env: &TestEnv, cli: &mut pty_expect::PtySession, id: &str, call: &str) -> String {
    let prompt = format!(
        "PARITY_SCENARIO:tool_concurrency TOOL_BATCH:{}",
        json!([{"id":call, "name":"read_tool_output", "input":{"id":id,"limit":1}}])
    );
    common::run_turn(
        cli,
        &prompt,
        env.timeout(),
        "read one page in the active session",
    );
    env.captured_message_bodies().pop().unwrap()
}

fn explore(id: &str, prompt: &str) -> Value {
    json!({"id":id,"name":"agent_spawn","input":{"agent":"Explore","description":"Check a page",
        "prompt":prompt,"run_in_background":false}})
}

#[test]
fn child_search_respects_host_summary_only_mode() {
    let env = TestEnv::new_mock("child-summary");
    let (url, server) = search_server(
        200,
        json!({"results":[{"title":"Rust","url":"https://rust-lang.org/","score":1,
            "content":"summary","raw_content":"private page"}]}),
    );
    let mut cli = env.spawn_with_env(
        &[
            "--allowedTools",
            "agent_spawn,WebSearch",
            "--permission-mode",
            "read-only",
        ],
        &[
            ("SUDOCODE_TAVILY_API_KEY", "bocha-fixture-key"),
            ("SUDOCODE_TAVILY_API_URL", &url),
            ("SUDOCODE_WEB_SEARCH_PROVIDER", "tavily"),
        ],
    );
    let search = explore("summary", "PARITY_SCENARIO:web_search_roundtrip Find pages");
    common::run_turn(
        &mut cli,
        &env.tool_batch_prompt(&json!([search])),
        env.timeout(),
        "summary-only child",
    );
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
    server.join().unwrap();
    let reply = env
        .captured_message_bodies()
        .into_iter()
        .find(|body| {
            body.contains("toolu_web_search")
                && body.contains("summary")
                && body.contains("snippet")
        })
        .expect("child sent its search result");
    let result = search_tool_result(&reply, "toolu_web_search");
    let hit = &result["results"][1]["content"][0];
    assert_eq!(hit["snippet"], "summary");
    assert!(hit.get("bodyRef").is_none());
    assert!(!result.to_string().contains("private page"));
    let request: Value = serde_json::from_str(&reply).unwrap();
    assert!(!request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|tool| tool["name"] == "read_tool_output" || tool["name"] == "WebFetch"));
}

#[test]
fn subagent_search_pages_are_private_and_webfetch_denial_is_inherited() {
    let env = TestEnv::new_mock("child-search");
    std::fs::write(
        env.config_home().join("settings.json"),
        r#"{"permissions":{"deny":["PowerShell"]}}"#,
    )
    .unwrap();
    let (url, server) = search_server(
        200,
        json!({"results":[{"title":"Rust","url":"https://rust-lang.org/","score":1,
            "content":"summary","raw_content":"needle in child page"}]}),
    );
    let mut cli = env.spawn_with_env(
        &["--permission-mode", "danger-full-access"],
        &[
            ("SUDOCODE_DENIED_TOOLS", " WebFetch, WebFetch "),
            ("SUDOCODE_TAVILY_API_KEY", "bocha-fixture-key"),
            ("SUDOCODE_TAVILY_API_URL", &url),
            ("SUDOCODE_WEB_SEARCH_PROVIDER", "tavily"),
        ],
    );
    let search = explore(
        "research",
        "PARITY_SCENARIO:web_search_roundtrip Find pages",
    );
    common::run_turn(
        &mut cli,
        &env.tool_batch_prompt(&json!([search])),
        env.timeout(),
        "child searches and reads its own page",
    );
    server.join().unwrap();
    let reply = env
        .captured_message_bodies()
        .into_iter()
        .find(|body| body.contains("page-window"))
        .expect("child sent its page read result");
    let results = search_tool_result(&reply, "toolu_web_search");
    let id = results["results"][1]["content"][0]["bodyRef"]
        .as_str()
        .unwrap();
    assert_eq!(
        search_tool_result(&reply, "page-window")["content"],
        "needle in child page"
    );

    // Force calls even though the provider must not see WebFetch in either catalog.
    let trap = TcpListener::bind("127.0.0.1:0").unwrap();
    trap.set_nonblocking(true).unwrap();
    let target = format!("http://{}/page", trap.local_addr().unwrap());
    let probe = |who: &str| {
        json!([
            {"id":format!("{who}-read"),"name":"read_tool_output","input":{"id":id}},
            {"id":format!("{who}-fetch"),"name":"WebFetch","input":{"url":target,"prompt":"Read page"}}
        ])
    };
    let mut calls = probe("parent");
    let sibling = explore("sibling", &env.tool_batch_prompt(&probe("sibling")));
    calls.as_array_mut().unwrap().push(sibling);
    common::run_turn(
        &mut cli,
        &env.tool_batch_prompt(&calls),
        env.timeout(),
        "parent and sibling cannot read the child page or fetch the URL",
    );
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
    assert_eq!(
        trap.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    let mut responses = std::collections::BTreeMap::new();
    for body in env.captured_message_bodies() {
        let request: Value = serde_json::from_str(&body).unwrap();
        let tools = request["tools"].as_array().unwrap();
        for name in ["WebSearch", "read_tool_output"] {
            assert!(tools.iter().any(|tool| tool["name"] == name), "{name}");
        }
        for denied in ["WebFetch", "PowerShell"] {
            assert!(!tools.iter().any(|tool| tool["name"] == denied));
            assert!(!request["system"].to_string().contains(denied));
        }
        for block in wire_requests::request_tool_blocks(&request) {
            if let Some(id) = block["tool_use_id"].as_str() {
                responses.insert(id.to_owned(), block);
            }
        }
    }
    for who in ["parent", "sibling"] {
        let read = &responses[&format!("{who}-read")];
        assert_eq!(read["is_error"], true, "{read}");
        assert!(read["content"]
            .as_str()
            .unwrap()
            .contains("unavailable in this session"));
        let fetch = &responses[&format!("{who}-fetch")];
        assert_eq!(fetch["is_error"], true, "{fetch}");
    }
}

#[test]
fn tavily_pages_survive_resume_and_stay_out_of_other_sessions_and_forks() {
    let env = TestEnv::new_mock("tavily-lifecycle");
    let (url, server) = search_server(
        200,
        json!({"results":[
            {"title":"No body","url":"https://rust-lang.org/","score":1,"content":"First"},
            {"title":"Source","url":"https://rust-lang.org/page?sku=1&lot=2#details","score":1,"content":"Second","raw_content":"价款及税率 private-page"}
        ]}),
    );
    let requests = tavily_roundtrip(&env, &url, "WebSearch,read_tool_output", "10", "Find pages");
    server.join().unwrap();
    let search = search_tool_result(&requests[1], "toolu_web_search");
    let page = &search["results"][1]["content"][1];
    assert_eq!(
        page["url"],
        "https://rust-lang.org/page?sku=1&lot=2#details"
    );
    let id = page["bodyRef"].as_str().unwrap();
    let store = runtime::SessionStore::from_cwd(env.workspace_root()).unwrap();
    let source = store.list_sessions().unwrap().pop().unwrap();
    let pages = runtime::Session::search_pages_dir_for(&source.path, &source.id).unwrap();
    assert!(pages.is_dir());
    assert!(!std::fs::read_to_string(&source.path)
        .unwrap()
        .contains("private-page"));

    let mut other = env.spawn_with_env(&["--permission-mode", "read-only"], &[]);
    common::expect_input_line_cleared(&other, env.timeout(), "another session started");
    let denied = ask_for_page(&env, &mut other, id, "another-session");
    assert!(denied.contains("WebSearch page unavailable in this session"));
    other.send("/exit\r").unwrap();
    assert_eq!(other.expect_eof().unwrap(), 0);

    let mut cli = env.spawn_with_env(
        &["--resume", &source.id, "--permission-mode", "read-only"],
        &[],
    );
    common::expect_input_line_cleared(&cli, env.timeout(), "source session restored");
    let resumed = ask_for_page(&env, &mut cli, id, "resumed-read");
    let result = search_tool_result(&resumed, "resumed-read");
    assert_eq!(result["content"], "价");
    assert_eq!(result["nextOffset"], 3);
    cli.send("/session fork search-fork\r").unwrap();
    cli.expect("Session forked").unwrap();
    common::expect_input_line_cleared(&cli, env.timeout(), "fork published");
    let denied = ask_for_page(&env, &mut cli, id, "fork-read");
    assert!(denied.contains("WebSearch page unavailable in this session"));
    assert!(!denied.contains("private-page"));
    cli.send(&format!("/session delete {} --force\r", source.id))
        .unwrap();
    cli.expect("Session deleted").unwrap();
    let deadline = Instant::now() + env.timeout();
    while pages.exists() || source.path.exists() {
        assert!(
            Instant::now() < deadline,
            "session did not reclaim search pages"
        );
        thread::sleep(Duration::from_millis(20));
    }
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}
