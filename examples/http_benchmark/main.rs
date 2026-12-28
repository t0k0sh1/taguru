//! HTTP-level load benchmark: the whole server — routing, auth, locks,
//! WAL, serialization — under concurrent clients, not the bare
//! `Context` the `benchmark` example times. Drives a RUNNING server
//! (never starts one: measure the deployment you actually run, over
//! the network you actually cross) through three phases — seed writes,
//! concurrent reads, a mixed read/write blend — and reports
//! throughput, latency percentiles, and every non-2xx.
//!
//! ```sh
//! # a scratch server to point at, if none is running:
//! #   TAGURU_DATA_DIR=$(mktemp -d) cargo run --release &
//! cargo run --release --example http_benchmark -- \
//!     --url http://127.0.0.1:8248 --concurrency 8 --requests 2000
//! ```
//!
//! Treat the numbers as RELATIVE — across commits, across
//! configurations (WAL on/off, cache sizes), across `--concurrency` —
//! never as absolutes. The benchmark writes into (and afterwards
//! deletes) one context named `http-benchmark`, created through
//! `POST /contexts` and addressed by the id the server mints for it.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

struct Config {
    url: String,
    token: Option<String>,
    concurrency: usize,
    requests: usize,
    seed: usize,
}

/// The scratch context's display name. Names are not unique and paths
/// take ids, so the name only finds leftovers from aborted runs.
const CONTEXT_NAME: &str = "http-benchmark";

fn main() {
    let config = parse_args();
    let client = Client {
        // Error statuses come back as responses so the drain below can
        // read their body to EOF and keep the connection pooled.
        agent: ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(30)))
            .http_status_as_error(false)
            .max_redirects(0)
            .build()
            .into(),
        url: config.url.clone(),
        token: config.token.clone(),
    };

    // Fresh context, always: a leftover from an aborted run would
    // skew the seed phase. Leftovers are found by name, since only the
    // directory listing maps a name to its ids — every page of it,
    // keyset-walked on `(name, id)`, so a long directory cannot hide one.
    let mut leftovers: Vec<String> = Vec::new();
    let mut cursor: Option<(String, String)> = None;
    loop {
        let path = match &cursor {
            None => "/contexts?limit=1000".to_string(),
            Some((name, id)) => format!(
                "/contexts?limit=1000&after={}&after_id={}",
                query_escape(name),
                query_escape(id)
            ),
        };
        let page = client
            .call_json("GET", &path, None)
            .expect("listing contexts must succeed — is the server up, and the token right?");
        let rows = page["result"]["contexts"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let Some(last) = rows.last() else { break };
        cursor = Some((
            last["name"].as_str().unwrap_or_default().to_string(),
            last["id"].as_str().unwrap_or_default().to_string(),
        ));
        leftovers.extend(
            rows.iter()
                .filter(|row| row["name"] == CONTEXT_NAME)
                .filter_map(|row| row["id"].as_str().map(str::to_string)),
        );
    }
    for id in leftovers {
        let _ = client.call("DELETE", &format!("/contexts/{id}"), None);
    }
    let created = client
        .call_json(
            "POST",
            "/contexts",
            Some(serde_json::json!({
                "name": CONTEXT_NAME,
                "description": "http_benchmark scratch",
            })),
        )
        .expect("create must succeed — is the server up, and the token right?");
    let context_id = created["result"]["id"]
        .as_str()
        .expect("the create response carries the minted id")
        .to_string();
    let context_id = context_id.as_str();

    println!(
        "target {} · concurrency {} · {} requests per phase\n",
        config.url, config.concurrency, config.requests
    );

    // Phase 1 — seed writes: batches of 100 associations over a pool
    // of subjects, the shape extract-driven ingest produces.
    let seeded = AtomicUsize::new(0);
    let batches = config.seed.div_ceil(100);
    let write_stats = run_phase("seed writes (batches of 100)", &config, batches, |_| {
        let start = seeded.fetch_add(100, Ordering::Relaxed);
        let batch: Vec<serde_json::Value> = (start..start + 100)
            .map(|index| {
                serde_json::json!({
                    "subject": format!("概念{}", index % (config.seed / 20).max(1)),
                    "label": format!("関係{}", index % 97),
                    "object": format!("対象{index}"),
                    "weight": 1.0,
                    "source_id": format!("doc-{}.md", index % 500),
                })
            })
            .collect();
        client.call(
            "POST",
            &format!("/contexts/{context_id}/associations"),
            Some(serde_json::Value::Array(batch)),
        )
    });
    write_stats.print(batches * 100, "association");

    // Phase 2 — concurrent reads: recall + activate over the seeded
    // vocabulary, the retrieval loop's two ends.
    let turn = AtomicUsize::new(0);
    let read_stats = run_phase("reads (recall/activate)", &config, config.requests, |_| {
        let index = turn.fetch_add(1, Ordering::Relaxed);
        let cue = format!("概念{}", index % (config.seed / 20).max(1));
        if index.is_multiple_of(2) {
            client.call(
                "POST",
                &format!("/contexts/{context_id}/recall"),
                Some(serde_json::json!({"cue": cue})),
            )
        } else {
            client.call(
                "POST",
                &format!("/contexts/{context_id}/activate"),
                Some(serde_json::json!({"origins": [cue], "limit": 20})),
            )
        }
    });
    read_stats.print(config.requests, "request");

    // Phase 3 — mixed: 90% reads, 10% single-association writes; the
    // same-context write lock and the WAL fsync now sit inside the
    // read path's world.
    let turn = AtomicUsize::new(0);
    let mixed_stats = run_phase(
        "mixed (90% read / 10% write)",
        &config,
        config.requests,
        |_| {
            let index = turn.fetch_add(1, Ordering::Relaxed);
            let cue = format!("概念{}", index % (config.seed / 20).max(1));
            if index.is_multiple_of(10) {
                client.call(
                    "POST",
                    &format!("/contexts/{context_id}/associations"),
                    Some(serde_json::json!([{
                        "subject": cue, "label": "追記", "object": format!("値{index}"),
                        "weight": 1.0, "source_id": "mixed.md",
                    }])),
                )
            } else {
                client.call(
                    "POST",
                    &format!("/contexts/{context_id}/recall"),
                    Some(serde_json::json!({"cue": cue})),
                )
            }
        },
    );
    mixed_stats.print(config.requests, "request");

    let _ = client.call("DELETE", &format!("/contexts/{context_id}"), None);
}

struct Client {
    agent: ureq::Agent,
    url: String,
    token: Option<String>,
}

impl Client {
    fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> Result<(), String> {
        self.send(method, path, body).map(drop)
    }

    /// `call`, answering the parsed JSON body — for the setup calls
    /// that need the server's reply (the listing, the minted id).
    fn call_json(
        &self,
        method: &str,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> Result<serde_json::Value, String> {
        let text = self.send(method, path, body)?;
        serde_json::from_str(&text).map_err(|error| format!("unparseable reply: {error}"))
    }

    fn send(
        &self,
        method: &str,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> Result<String, String> {
        let mut request = ureq::http::Request::builder()
            .method(method)
            .uri(format!("{}{path}", self.url));
        if let Some(token) = &self.token {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
        let response = match body {
            Some(body) => request
                .header("Content-Type", "application/json")
                .body(body.to_string())
                .map(|request| self.agent.run(request)),
            None => request.body(()).map(|request| self.agent.run(request)),
        };
        match response.map_err(|error| format!("request assembly failed: {error}"))? {
            // Drain even the error bodies: ureq only pools a connection
            // whose body was read to EOF, so discarding a 4xx/5xx
            // response unread closes the socket and forces the worker's
            // next request onto a fresh handshake — skewing exactly the
            // throughput/latency numbers this tool reports, worst when
            // probing the server's own 429/503 ceilings.
            Ok(mut reply) => {
                let code = reply.status().as_u16();
                let text = reply.body_mut().read_to_string().unwrap_or_default();
                if reply.status().is_success() {
                    Ok(text)
                } else {
                    Err(format!("HTTP {code}"))
                }
            }
            Err(error) => Err(format!("transport: {error}")),
        }
    }
}

/// Latencies in micros plus the failure tally, merged across workers.
struct PhaseStats {
    label: &'static str,
    latencies_us: Vec<u64>,
    failures: usize,
    wall: Duration,
}

fn run_phase(
    label: &'static str,
    config: &Config,
    total: usize,
    one_request: impl Fn(usize) -> Result<(), String> + Sync,
) -> PhaseStats {
    let issued = AtomicUsize::new(0);
    let failures = AtomicUsize::new(0);
    let one_request = &one_request;
    let started = Instant::now();
    let latencies: Vec<u64> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..config.concurrency)
            .map(|_| {
                scope.spawn(|| {
                    let mut mine: Vec<u64> = Vec::new();
                    loop {
                        let index = issued.fetch_add(1, Ordering::Relaxed);
                        if index >= total {
                            break mine;
                        }
                        let call_started = Instant::now();
                        if let Err(error) = one_request(index)
                            && failures.fetch_add(1, Ordering::Relaxed) < 3
                        {
                            eprintln!("{label}: {error}");
                        }
                        mine.push(call_started.elapsed().as_micros() as u64);
                    }
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().expect("worker must not panic"))
            .collect()
    });
    PhaseStats {
        label,
        latencies_us: latencies,
        failures: failures.load(Ordering::Relaxed),
        wall: started.elapsed(),
    }
}

impl PhaseStats {
    fn print(mut self, units: usize, unit: &str) {
        self.latencies_us.sort_unstable();
        let calls = self.latencies_us.len().max(1);
        let percentile = |p: f64| -> f64 {
            let index = ((calls as f64 * p).ceil() as usize).clamp(1, calls) - 1;
            self.latencies_us[index] as f64 / 1000.0
        };
        println!(
            "{:<32} {:>8.0} {unit}s/s · p50 {:>7.2} ms · p95 {:>7.2} ms · p99 {:>7.2} ms{}",
            self.label,
            units as f64 / self.wall.as_secs_f64(),
            percentile(0.50),
            percentile(0.95),
            percentile(0.99),
            match self.failures {
                0 => String::new(),
                failed => format!(" · {failed} FAILED"),
            },
        );
    }
}

fn parse_args() -> Config {
    let mut config = Config {
        url: std::env::var("TAGURU_URL").unwrap_or_else(|_| "http://127.0.0.1:8248".to_string()),
        token: std::env::var("TAGURU_API_TOKEN").ok(),
        concurrency: 8,
        requests: 2000,
        seed: 10_000,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = |name: &str| {
            args.next()
                .unwrap_or_else(|| panic!("{name} needs a value"))
        };
        match arg.as_str() {
            "--url" => config.url = value("--url"),
            "--token" => config.token = Some(value("--token")),
            "--concurrency" => {
                config.concurrency = value("--concurrency").parse().expect("--concurrency")
            }
            "--requests" => config.requests = value("--requests").parse().expect("--requests"),
            "--seed-associations" => {
                config.seed = value("--seed-associations").parse().expect("--seed")
            }
            other => panic!("unknown argument '{other}' (see examples/http_benchmark/README.md)"),
        }
    }
    // Floor every count at 1: a zero-request or zero-seed phase records
    // no latencies, and PhaseStats::print would then index an empty
    // vector and panic. One request is a degenerate-but-valid run.
    config.concurrency = config.concurrency.max(1);
    config.requests = config.requests.max(1);
    config.seed = config.seed.max(1);
    config
}

/// Percent-encodes one query value: display names are free-form, so a
/// `&`, `=`, `#` or space in the paging cursor must not split the query.
fn query_escape(value: &str) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (byte as char).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}
