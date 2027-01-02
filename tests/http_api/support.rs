//! Shared server harness for the http_api integration-test cluster: the
//! spawned-binary wrapper ([`Server`]), its plain HTTP client helpers, and
//! the offline-import helpers ([`run_import`], [`batch_dir`], [`post_import`])
//! more than one cluster file needs.

use std::path::PathBuf;
use std::process::{Child, ChildStdout, Command, Stdio};

use serde_json::{Value, json};

#[allow(unused_imports)]
#[path = "../common/spawn.rs"]
pub(crate) mod common;
#[allow(unused_imports)]
pub use common::context_stem;

/// [`common::read_listen_line`], then spawns a thread draining whatever
/// follows so the child never blocks writing to a full stdout pipe —
/// for the long-lived servers this harness keeps running past the
/// listen line (as opposed to the short-lived spawns elsewhere in this
/// directory, which read the line and move on).
fn read_listen_line_and_drain(label: &str, stdout: ChildStdout) -> String {
    let (addr, lines) = common::read_listen_line(label, stdout);
    std::thread::spawn(move || for _ in lines {});
    addr
}

/// A canonical context id no test ever creates — the id a member list
/// names when the point is "this context does not exist" (#965: a bare
/// name like "ghost" is not an id and is refused as such, a different
/// refusal).
#[allow(dead_code)]
pub const GHOST_ID: &str = "00000000-0000-4000-8000-00000000dead";

/// A canonical `group` id no test ever creates — a dangling child a
/// test plants straight into a `.group` file (#994: children are ids).
#[allow(dead_code)]
pub const GHOST_GROUP_ID: &str = "00000000-0000-4000-9000-00000000dead";

/// The source ids of one `GET /contexts/{id}/sources` page, in page
/// order, as a JSON array — `entries[].id` (#1039: the listing carries
/// no bare id array).
#[allow(dead_code)]
pub fn listed_source_ids(page: &Value) -> Value {
    page["entries"]
        .as_array()
        .unwrap_or_else(|| panic!("a source page carries entries: {page}"))
        .iter()
        .map(|entry| entry["id"].clone())
        .collect()
}

/// A fixed canonical context id derived from `seed` — the same
/// construction the server's `derived_context_id` uses (SHA-256's first
/// sixteen bytes in a v4 UUID layout), so a test can also compute the
/// default artifact id of a source context. For tests that declare an
/// id-keyed setting (`TAGURU_KEY_GRANTS`, `TAGURU_CONTEXT_QUOTAS`, #966)
/// in the environment BEFORE the server boots: they name `fixed_id(name)`
/// there and create the context under it with [`Server::create_fixed`].
#[allow(dead_code)]
pub fn fixed_id(seed: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(seed.as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Builder::from_random_bytes(bytes)
        .into_uuid()
        .to_string()
}

/// The id a source context's default communities artifact lives under.
#[allow(dead_code)]
pub fn communities_artifact_id(source_id: &str) -> String {
    fixed_id(&format!("{source_id}::communities"))
}

pub const NO_FLUSH: (&str, &str) = ("TAGURU_FLUSH_SECS", "3600");

/// One running server on its own port and data directory, killed and
/// cleaned up on drop.
pub struct Server {
    child: Child,
    pub base: String,
    pub data_dir: PathBuf,
}

impl Server {
    pub fn start(tag: &str) -> Self {
        Self::start_with_env(tag, &[])
    }

    pub fn start_with_env(tag: &str, extra_env: &[(&str, &str)]) -> Self {
        let data_dir = common::scratch_dir(&format!("http-{tag}"));
        Self::spawn(tag, data_dir, extra_env)
    }

    pub fn start_on(tag: &str, data_dir: PathBuf) -> Self {
        Self::spawn(tag, data_dir, &[])
    }

    /// [`Server::start_on`] with extra environment — for reusing a
    /// directory whose meaning depends on flags (a replica's cache
    /// promoted to a writer, a takeover acknowledgment).
    pub fn start_on_with_env(tag: &str, data_dir: PathBuf, extra_env: &[(&str, &str)]) -> Self {
        Self::spawn(tag, data_dir, extra_env)
    }

    /// [`Server::start_with_env`] plus `--config FILE` and stderr
    /// captured to a file — for the keyring-reload tests, which
    /// rewrite the config at runtime and then assert on the audit
    /// lines the reload leaves behind.
    pub fn start_with_config(
        tag: &str,
        config: &std::path::Path,
        stderr_to: &std::path::Path,
        extra_env: &[(&str, &str)],
    ) -> Self {
        let config = config.to_str().expect("config path must be UTF-8");
        Self::spawn_logging_to(tag, &["--config", config], stderr_to, extra_env)
    }

    pub fn start_logging_to(
        tag: &str,
        stderr_to: &std::path::Path,
        extra_env: &[(&str, &str)],
    ) -> Self {
        Self::spawn_logging_to(tag, &[], stderr_to, extra_env)
    }

    fn spawn_logging_to(
        tag: &str,
        args: &[&str],
        stderr_to: &std::path::Path,
        extra_env: &[(&str, &str)],
    ) -> Self {
        let data_dir = common::scratch_dir(&format!("http-{tag}"));
        let stderr =
            std::fs::File::create(stderr_to).expect("stderr capture file must be creatable");
        Self::spawn_with_stderr(tag, data_dir, args, extra_env, Stdio::from(stderr))
    }

    /// The OS process id, for tests that inspect the running child
    /// directly (e.g. its thread count) rather than through its API.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// The file stem (the `context`'s id, ADR 0045) of the context
    /// named `name` in this server's data directory — the bridge for
    /// tests that reach into the files behind the API.
    #[allow(dead_code)]
    pub fn context_stem(&self, name: &str) -> String {
        common::context_stem(&self.data_dir, name)
    }

    /// The id-stem of the `group` this server's data directory records
    /// under `name` (#994: `group` files are stemmed by id).
    pub fn group_stem(&self, name: &str) -> String {
        common::group_stem(&self.data_dir, name)
    }

    /// The id of the `group` named `name` (read off its file in this
    /// server's data directory) — the path id a test that created the
    /// `group` by name builds `/groups/{id}/…` paths from (#995).
    /// Panics when no file records the name.
    #[allow(dead_code)]
    pub fn gx(&self, name: &str) -> String {
        self.group_stem(name)
    }

    /// [`Server::gx`] for a name that may not resolve — `None` where
    /// `gx` panics. For asserting that no `group` carries the name.
    #[allow(dead_code)]
    pub fn try_gx(&self, name: &str) -> Option<String> {
        common::try_group_stem(&self.data_dir, name)
    }

    /// [`Server::gx`] over HTTP (`GET /groups`) instead of the data
    /// directory — the resolver that works on a ROUTER handle. Panics
    /// unless exactly one row carries the name.
    #[allow(dead_code)]
    pub fn gx_http(&self, name: &str) -> String {
        let listing = self.ok("GET", "/groups", None);
        let rows: Vec<&Value> = listing["groups"]
            .as_array()
            .expect("group rows")
            .iter()
            .filter(|row| row["name"] == json!(name))
            .collect();
        assert_eq!(
            rows.len(),
            1,
            "exactly one group row named '{name}': {listing}"
        );
        rows[0]["id"].as_str().expect("a row id").to_string()
    }

    /// `POST /groups` with `name` plus `body`'s fields, asserting
    /// success and handing back the minted id from the response row —
    /// the one-liner most tests want where the old wire's
    /// `PUT /groups/{name}` stood.
    #[allow(dead_code)]
    pub fn create_group(&self, name: &str, body: Option<Value>) -> String {
        let row = self.ok("POST", "/groups", group_body(name, body));
        row["id"]
            .as_str()
            .unwrap_or_else(|| panic!("create must answer the row: {row}"))
            .to_string()
    }

    /// The path id for the `context` named `name` — shorthand for
    /// [`Server::context_stem`] wherever a test creates by display
    /// name and then builds `/contexts/{id}/…` paths (#964). Panics
    /// when no sidecar records the name, like `context_stem` itself.
    #[allow(dead_code)]
    pub fn cx(&self, name: &str) -> String {
        self.context_stem(name)
    }

    /// The ids of `names` as the sorted JSON array a group row's
    /// `context_ids` serves (#965) — id order, not name order, so a
    /// test spelling the members by name still compares like for like.
    #[allow(dead_code)]
    pub fn cx_sorted(&self, names: &[&str]) -> Value {
        let mut ids: Vec<String> = names.iter().map(|name| self.cx(name)).collect();
        ids.sort();
        json!(ids)
    }

    /// Creates a context under a CHOSEN id: a header-only import batch
    /// whose create block is `create` (`name` plus any of `description`,
    /// `pinned`, `dice_floor`, `semantic_floor`). For tests whose
    /// import streams are written as literals — a source header names
    /// its context by id (#965), so the context has to exist under the
    /// id the literal carries. Returns the import response.
    #[allow(dead_code)]
    pub fn create_with_id(&self, id: &str, create: Value) -> Value {
        let header = json!({
            "type": "source",
            "context_id": id,
            "id": "seed:create",
            "create": create,
        });
        let (status, body) = post_import(self, &format!("{header}\n"), None);
        assert_eq!(status, 200, "create_with_id {id}: {body}");
        body
    }

    /// Creates the context `name` under [`fixed_id`]`(name)` — the id an
    /// environment-declared grant or quota already names — and returns
    /// it.
    #[allow(dead_code)]
    pub fn create_fixed(&self, name: &str) -> String {
        let id = fixed_id(name);
        self.create_with_id(&id, json!({ "name": name }));
        id
    }

    /// [`Server::create_with_id`] as the key behind `token`.
    #[allow(dead_code)]
    pub fn create_with_id_as(&self, id: &str, create: Value, token: Option<&str>) -> Value {
        let header = json!({
            "type": "source",
            "context_id": id,
            "id": "seed:create",
            "create": create,
        });
        let (status, body) = post_import(self, &format!("{header}\n"), token);
        assert_eq!(status, 200, "create_with_id_as {id}: {body}");
        body
    }

    /// [`Server::create_fixed`] with a description, as the key behind
    /// `token` — for servers whose auth is on (a grant test).
    #[allow(dead_code)]
    pub fn create_fixed_as(&self, name: &str, description: &str, token: Option<&str>) -> String {
        let id = fixed_id(name);
        let header = json!({
            "type": "source",
            "context_id": id,
            "id": "seed:create",
            "create": {"name": name, "description": description},
        });
        let (status, body) = post_import(self, &format!("{header}\n"), token);
        assert_eq!(status, 200, "create_fixed_as {name}: {body}");
        id
    }

    /// [`Server::cx`] for a name that may not resolve — `None` where
    /// `cx` panics. For asserting absence, or for paths that must 404.
    #[allow(dead_code)]
    pub fn try_cx(&self, name: &str) -> Option<String> {
        common::try_context_stem(&self.data_dir, name)
    }

    /// [`Server::cx`] over HTTP (`GET /contexts`) instead of the data
    /// directory — the only resolver that works on a ROUTER handle,
    /// whose scratch dir holds a route map and no meta sidecars.
    /// Panics when no directory row carries the name.
    #[allow(dead_code)]
    pub fn cx_http(&self, name: &str) -> String {
        let listing = self.ok("GET", "/contexts", None);
        listing["contexts"]
            .as_array()
            .expect("directory rows")
            .iter()
            .find(|row| row["name"] == json!(name))
            .unwrap_or_else(|| panic!("no directory row is named '{name}': {listing}"))["id"]
            .as_str()
            .expect("a row id")
            .to_string()
    }

    /// `POST /contexts` with `name`, asserting success and handing
    /// back the minted id from the response row — the one-liner most
    /// tests want where the old wire's `PUT /contexts/{name}` stood.
    #[allow(dead_code)]
    pub fn create_context(&self, name: &str) -> String {
        let row = self.ok("POST", "/contexts", Some(json!({ "name": name })));
        row["id"]
            .as_str()
            .unwrap_or_else(|| panic!("create must answer the row: {row}"))
            .to_string()
    }

    /// Sends `signal` (e.g. "-HUP") to the running server without
    /// stopping it — the keyring-reload trigger.
    #[cfg(unix)]
    pub fn signal(&self, signal: &str) {
        let pid = self.child.id().to_string();
        Command::new("kill")
            .args([signal, &pid])
            .status()
            .expect("kill must run");
    }

    /// Spawns `taguru router` over the given map contents (written to a
    /// scratch file). The returned handle's `data_dir` is that scratch
    /// directory — the router itself holds no data; the field only
    /// keeps Drop's cleanup working.
    pub fn start_router(tag: &str, map_contents: &str, extra_env: &[(&str, &str)]) -> Self {
        Self::start_router_via(tag, map_contents, extra_env, "router")
    }

    /// Same as [`start_router`](Self::start_router), but naming the
    /// subcommand explicitly — `"route"` exercises the deprecated
    /// alias's real dispatch (issue #248 item 9), not just its
    /// `--help` text.
    pub fn start_router_via(
        tag: &str,
        map_contents: &str,
        extra_env: &[(&str, &str)],
        subcommand: &str,
    ) -> Self {
        Self::start_router_with_stderr(tag, map_contents, extra_env, subcommand, Stdio::inherit())
    }

    /// [`start_router`](Self::start_router) with the router's stderr
    /// written to `stderr_to` — the router twin of
    /// [`start_with_config`](Self::start_with_config)'s capture, for
    /// tests that read the process's own log after a stop.
    pub fn start_router_logging_to(
        tag: &str,
        map_contents: &str,
        extra_env: &[(&str, &str)],
        stderr_to: &std::path::Path,
    ) -> Self {
        let stderr =
            std::fs::File::create(stderr_to).expect("stderr capture file must be creatable");
        Self::start_router_with_stderr(tag, map_contents, extra_env, "router", Stdio::from(stderr))
    }

    fn start_router_with_stderr(
        tag: &str,
        map_contents: &str,
        extra_env: &[(&str, &str)],
        subcommand: &str,
        stderr: Stdio,
    ) -> Self {
        let dir = common::scratch_dir(&format!("router-{tag}"));
        std::fs::create_dir_all(&dir).expect("router scratch dir must be creatable");
        let map_path = dir.join("route-map");
        std::fs::write(&map_path, map_contents).expect("route map must be writable");

        let mut command = Command::new(env!("CARGO_BIN_EXE_taguru"));
        command.arg(subcommand);
        common::scrub_taguru_env(&mut command)
            .env("TAGURU_ADDR", "127.0.0.1:0")
            .env("TAGURU_ROUTE_MAP", &map_path);
        for (key, value) in extra_env {
            command.env(key, value);
        }
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(stderr)
            .spawn()
            .expect("router binary must spawn");
        let stdout = child.stdout.take().expect("stdout must be piped");
        let addr = read_listen_line_and_drain(&format!("router '{tag}'"), stdout);
        Self {
            child,
            base: format!("http://{addr}"),
            data_dir: dir,
        }
    }

    fn spawn(tag: &str, data_dir: PathBuf, extra_env: &[(&str, &str)]) -> Self {
        Self::spawn_with_stderr(tag, data_dir, &[], extra_env, Stdio::inherit())
    }

    fn spawn_with_stderr(
        tag: &str,
        data_dir: PathBuf,
        args: &[&str],
        extra_env: &[(&str, &str)],
        stderr: Stdio,
    ) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_taguru"));
        common::scrub_taguru_env(&mut command)
            .args(args)
            .env("TAGURU_ADDR", "127.0.0.1:0")
            .env("TAGURU_DATA_DIR", &data_dir)
            .env("TAGURU_FLUSH_SECS", "1");
        for (key, value) in extra_env {
            command.env(key, value);
        }
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(stderr)
            .spawn()
            .expect("server binary must spawn");

        let stdout = child.stdout.take().expect("stdout must be piped");
        let addr = read_listen_line_and_drain(&format!("server '{tag}'"), stdout);

        Self {
            child,
            base: format!("http://{addr}"),
            data_dir,
        }
    }

    /// One request; returns (status, parsed body). Non-JSON bodies come
    /// back as JSON strings.
    pub fn call(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        self.call_with_token(method, path, body, None)
    }

    /// [`Server::call`] with an explicit bearer token attached.
    pub fn call_with_token(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        token: Option<&str>,
    ) -> (u16, Value) {
        let mut request = ureq::http::Request::builder()
            .method(method)
            .uri(format!("{}{path}", self.base));
        if let Some(token) = token {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
        let response = match body {
            Some(body) => request
                .header("Content-Type", "application/json")
                .body(body.to_string())
                .map(|request| test_agent().run(request)),
            None => request.body(()).map(|request| test_agent().run(request)),
        };
        finish(response.expect("request must assemble"), method, path)
    }

    /// A raw request: the body goes out as-is, with a Content-Type only
    /// when one is given — for the header-omission cases the JSON
    /// helpers cannot express.
    pub fn call_raw(
        &self,
        method: &str,
        path: &str,
        body: Option<&str>,
        content_type: Option<&str>,
    ) -> (u16, Value) {
        let mut request = ureq::http::Request::builder()
            .method(method)
            .uri(format!("{}{path}", self.base));
        if let Some(content_type) = content_type {
            request = request.header("Content-Type", content_type);
        }
        let response = match body {
            Some(body) => request.body(body).map(|request| test_agent().run(request)),
            None => request.body(()).map(|request| test_agent().run(request)),
        };
        finish(response.expect("request must assemble"), method, path)
    }

    pub fn ok(&self, method: &str, path: &str, body: Option<Value>) -> Value {
        let (status, parsed) = self.call(method, path, body);
        assert_eq!(status, 200, "{method} {path} -> {parsed}");
        parsed["result"].clone()
    }

    /// One MCP `tools/call` round trip: builds the JSON-RPC envelope,
    /// asserts HTTP 200, and hands back the JSON-RPC `result` — whose
    /// `content`/`isError` the caller judges.
    pub fn call_tool(&self, id: u64, name: &str, arguments: Value) -> Value {
        let (status, answer) = self.call(
            "POST",
            "/mcp",
            Some(json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
                        "params": {"name": name, "arguments": arguments}})),
        );
        assert_eq!(status, 200, "{name} -> {answer}");
        answer["result"].clone()
    }

    /// Graceful stop (SIGTERM), waiting for the shutdown flush.
    pub fn stop_gracefully(self) -> PathBuf {
        self.stop_with("-TERM")
    }

    /// Hard kill (SIGKILL): no shutdown flush, no cleanup — whatever
    /// durability the server claims must come from the disk alone.
    pub fn stop_hard(self) -> PathBuf {
        self.stop_with("-KILL")
    }

    fn stop_with(mut self, signal: &str) -> PathBuf {
        let pid = self.child.id().to_string();
        Command::new("kill")
            .args([signal, &pid])
            .status()
            .expect("kill must run");
        if signal == "-TERM" {
            self = self.reap_gracefully(&pid);
        } else {
            let _ = self.child.wait();
        }
        let data_dir = self.data_dir.clone();
        // Drop must not re-kill or delete the directory we hand back.
        std::mem::forget(self);
        data_dir
    }

    /// Bounded reap for the graceful path. Every step of a healthy
    /// SIGTERM stop is itself bounded — the request drain by the
    /// request timeout, the OTLP flush by the SDK's 5s shutdown
    /// deadline — so a server still alive after
    /// [`GRACEFUL_EXIT_DEADLINE`] is wedged, and a bare `wait()` would
    /// sit until nextest's 120s kill with nothing to show for it
    /// (issue #693). Escalating names the wedge instead: the server's
    /// second-signal handler force-exits with code 130, so a second
    /// SIGTERM answered by 130 means the signal path was alive and the
    /// drain/flush is what stuck; a clean exit means the first stop
    /// either lost its SIGTERM or was merely slow (the two are
    /// indistinguishable from out here — the first stop may complete
    /// naturally just past the deadline, leaving the second SIGTERM
    /// nothing to interrupt); needing SIGKILL after both means the
    /// process was not taking signals at all. Panics with that verdict
    /// either way — the caller's assertions assume a graceful flush
    /// that did not happen. Consumes `self` so the unreapable branch
    /// can leak the handle: a child in an uninterruptible kernel sleep
    /// survives even SIGKILL, and `Drop`'s own unbounded `wait()`
    /// would repeat the very hang this ladder exists to prevent.
    fn reap_gracefully(mut self, pid: &str) -> Self {
        if wait_with_deadline(&mut self.child, GRACEFUL_EXIT_DEADLINE).is_some() {
            return self;
        }
        Command::new("kill")
            .args(["-TERM", pid])
            .status()
            .expect("kill must run");
        if let Some(status) = wait_with_deadline(&mut self.child, SECOND_TERM_DEADLINE) {
            let verdict = if status.code() == Some(130) {
                "the second-signal force-exit fired, so signal delivery works — \
                 the graceful drain or the shutdown flush is stuck"
            } else {
                "it exited cleanly — either the first SIGTERM never reached the \
                 shutdown handler, or the first stop was merely slow and finished \
                 just past the deadline"
            };
            // Reaped: Drop's wait() is the cached status, so cleanup is safe.
            drop(self);
            panic!(
                "server (pid {pid}) did not exit within {GRACEFUL_EXIT_DEADLINE:?} of \
                 SIGTERM but exited after a second one ({status}): {verdict}"
            );
        }
        Command::new("kill")
            .args(["-KILL", pid])
            .status()
            .expect("kill must run");
        if wait_with_deadline(&mut self.child, SECOND_TERM_DEADLINE).is_some() {
            drop(self);
            panic!(
                "server (pid {pid}) survived two SIGTERMs across \
                 {GRACEFUL_EXIT_DEADLINE:?} + {SECOND_TERM_DEADLINE:?} and needed \
                 SIGKILL — the process is not taking signals"
            );
        }
        // Even SIGKILL did not reap it: an uninterruptible kernel
        // sleep ignores every signal, and any further wait — Drop's
        // included — would hang exactly like the bare `wait()` this
        // ladder replaced. Leak the handle (one scratch dir under the
        // OS temp dir) and let the kernel finish it whenever the sleep
        // ends.
        std::mem::forget(self);
        panic!(
            "server (pid {pid}) is still unreaped {SECOND_TERM_DEADLINE:?} after \
             SIGKILL — stuck in an uninterruptible kernel sleep; leaving it to the OS"
        );
    }
}

#[cfg(unix)]
pub struct Run {
    pub code: Option<i32>,
    pub stderr: String,
}

#[cfg(unix)]
pub fn run_until_exit_or_listening(binary: &str, args: &[&str], env: &[(&str, &[u8])]) -> Run {
    use std::io::{BufRead, BufReader, Read};
    use std::os::unix::ffi::OsStrExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static RUNS: AtomicUsize = AtomicUsize::new(0);
    let run = RUNS.fetch_add(1, Ordering::Relaxed);
    let data_dir = batch_dir(&format!("run-data-{run}"));
    let mut command = Command::new(binary);
    common::scrub_taguru_env(&mut command)
        .env("TAGURU_ADDR", "127.0.0.1:0")
        .env("TAGURU_DATA_DIR", &data_dir)
        .args(args);
    for (key, value) in env {
        command.env(key, std::ffi::OsStr::from_bytes(value));
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("binary must spawn");
    let listening = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map_while(Result::ok)
        .any(|line| line.starts_with("listening on "));
    if listening {
        child.kill().unwrap();
    }
    let mut stderr = Vec::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_end(&mut stderr)
        .unwrap();
    let status = child.wait().unwrap();
    let _ = std::fs::remove_dir_all(&data_dir);
    Run {
        code: status.code(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    }
}

/// The graceful-stop escalation window (issue #693). Generous next to
/// a healthy stop's worst case (a request drain bounded by the 30s
/// default request timeout applies only when a call is in flight, and
/// these synchronous tests never stop mid-call), tight next to
/// nextest's 120s kill, so the escalation verdict lands well before
/// the whole run is cancelled.
const GRACEFUL_EXIT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);

/// After a second SIGTERM the server either force-exits on the spot
/// (its second-signal handler calls `exit(130)`) or is not handling
/// signals — nothing legitimate takes longer than this.
const SECOND_TERM_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);

/// Polls `child` until it exits or `deadline` passes — `try_wait` in a
/// loop, never `wait`, so the caller keeps its escalation options
/// against a wedged process (issue #693).
fn wait_with_deadline(
    child: &mut Child,
    deadline: std::time::Duration,
) -> Option<std::process::ExitStatus> {
    let started = std::time::Instant::now();
    loop {
        if let Some(status) = child.try_wait().expect("try_wait must run") {
            return Some(status);
        }
        if started.elapsed() >= deadline {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

/// The tests' HTTP client: 4xx/5xx come back as responses — the
/// helpers assert on status, they never want an error for one.
pub fn test_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .into()
}

/// [`test_agent`], except redirects come back unfollowed — for the
/// OAuth flows that assert on the 303 itself (and must not chase a
/// Location pointing at the real external callback host).
pub fn no_redirect_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .max_redirects(0)
        .http_status_as_error(false)
        .build()
        .into()
}

/// One header as text, "" when absent — ureq 2's `header()` accessor,
/// which half these tests were written against.
pub fn header_text(response: &ureq::http::Response<ureq::Body>, name: &str) -> String {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string()
}

/// Shared response tail: status plus parsed JSON body (or the raw
/// text when it is not JSON).
pub fn finish(
    response: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    method: &str,
    path: &str,
) -> (u16, Value) {
    let (status, text) = match response {
        Ok(mut response) => (
            response.status().as_u16(),
            response.body_mut().read_to_string().unwrap_or_default(),
        ),
        Err(error) => panic!("request {method} {path} failed: {error}"),
    };
    let parsed = serde_json::from_str(&text).unwrap_or(Value::String(text));
    (status, parsed)
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.data_dir);
    }
}

/// Runs `taguru import` against `data_dir`, hermetic the same way the
/// server spawns are: nothing from the developer shell reaches it.
pub fn run_import(data_dir: &std::path::Path, args: &[&str]) -> (i32, String, String) {
    let mut full_args = vec!["import"];
    full_args.extend_from_slice(args);
    run_cli(
        &full_args,
        &[("TAGURU_DATA_DIR", &data_dir.to_string_lossy())],
    )
}

/// Runs any `taguru` subcommand hermetically — nothing from the
/// developer's own shell environment reaches the child. A more general
/// version of [`run_import`] (which fixes the subcommand and
/// `TAGURU_DATA_DIR` itself) for callers that need to pass the
/// subcommand and every flag themselves — e.g. `export --url`.
pub fn run_cli(args: &[&str], extra_env: &[(&str, &str)]) -> (i32, String, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_taguru"));
    common::scrub_taguru_env(&mut command)
        // import-only vars scrub_taguru_env doesn't know about.
        .env_remove("TAGURU_WAL")
        .env_remove("TAGURU_WAL_MAX_BYTES")
        .env_remove("TAGURU_CACHE_BYTES")
        .args(args);
    for (key, value) in extra_env {
        command.env(key, value);
    }
    let output = command.output().expect("CLI must run");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// Reads one HTTP/1.1 request off `stream`: header lines up to the blank
/// line, then exactly `Content-Length` more body bytes (0 if absent).
/// Header names come back lower-cased. `None` means the connection
/// closed before a header terminator ever showed up — a probe or a
/// half-open connection, not a real request. Shared by every hand-rolled
/// fake server below (`FakeCollector`, `FakeShard`) so the same
/// read-until-`\r\n\r\n`-then-drain-the-body loop exists once.
fn read_http_request(
    stream: &mut std::net::TcpStream,
) -> Option<(std::collections::HashMap<String, String>, Vec<u8>)> {
    use std::io::Read;
    // `FakeCollector`/`FakeShard` serve one connection at a time on a
    // single accept thread — a client that opens a connection and never
    // finishes sending would otherwise block this call forever, stalling
    // every later request to the same fake server.
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(30)));
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return None,
            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
        }
        if let Some(at) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break at + 4;
        }
    };
    let header_text = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let mut headers = std::collections::HashMap::new();
    for line in header_text.lines().skip(1) {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let length: usize = headers
        .get("content-length")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    while buffer.len() < header_end + length {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
        }
    }
    let body = buffer[header_end..].to_vec();
    Some((headers, body))
}

/// Spawns a thread accepting connections on `listener`: each
/// successfully-parsed request goes through `respond`, whose returned
/// bytes are written back verbatim. The one accept loop behind
/// [`FakeCollector`] and [`FakeShard`] — the fakes differ only in what
/// they record and what they answer.
fn spawn_fake_server(
    listener: std::net::TcpListener,
    mut respond: impl FnMut(std::collections::HashMap<String, String>, Vec<u8>) -> Vec<u8>
    + Send
    + 'static,
) {
    use std::io::Write;
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let Some((headers, body)) = read_http_request(&mut stream) else {
                continue;
            };
            let response = respond(headers, body);
            let _ = stream.write_all(&response);
        }
    });
}

/// A single-purpose OTLP/HTTP sink: accepts POSTs, stores every body,
/// answers 200. Runs until the test process exits. Shared by every
/// tracing test that needs a real OTLP wire target — `FakeCollector`
/// exposes the complete exported shape (parent ids, attributes,
/// events, status, resource), which is why ADR 0008 §3 chose it over
/// `opentelemetry_sdk`'s in-memory exporter (which cannot see spans
/// from the spawned server process these tests drive anyway).
pub struct FakeCollector {
    pub endpoint: String,
    bodies: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

impl FakeCollector {
    pub fn start() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("collector must bind");
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let bodies = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = bodies.clone();
        spawn_fake_server(listener, move |_headers, body| {
            sink.lock()
                .unwrap()
                .push(String::from_utf8_lossy(&body).to_string());
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
              Content-Length: 2\r\nConnection: close\r\n\r\n{}"
                .to_vec()
        });
        Self { endpoint, bodies }
    }

    /// Every span object exported so far, flattened across batches.
    pub fn spans(&self) -> Vec<Value> {
        let mut spans = Vec::new();
        for body in self.bodies.lock().unwrap().iter() {
            let Ok(parsed) = serde_json::from_str::<Value>(body) else {
                continue;
            };
            for resource_spans in parsed["resourceSpans"].as_array().into_iter().flatten() {
                for scope_spans in resource_spans["scopeSpans"]
                    .as_array()
                    .into_iter()
                    .flatten()
                {
                    for span in scope_spans["spans"].as_array().into_iter().flatten() {
                        let mut span = span.clone();
                        span["resource"] = resource_spans["resource"].clone();
                        spans.push(span);
                    }
                }
            }
        }
        spans
    }

    /// Every raw request body received so far — for the sentinel test
    /// that must prove a nonce appears NOWHERE in the wire payload,
    /// not just outside the attributes/events [`spans`] already
    /// parses out.
    pub fn raw_bodies(&self) -> Vec<String> {
        self.bodies.lock().unwrap().clone()
    }
}

/// A span's OTLP status code — `tracing-opentelemetry` consumes the
/// `otel.status_code` tracing field entirely into this real `status`
/// object, so it never shows up via [`attribute`] the way an ordinary
/// field does. `0` (UNSET, the default when a span never touched
/// status) / `1` (OK) / `2` (ERROR) per the OTLP `trace.proto`
/// `StatusCode` enum.
pub fn status_code(span: &Value) -> i64 {
    span["status"]["code"].as_i64().unwrap_or(0)
}

/// One attribute value out of the OTLP attribute list shape
/// `[{"key": ..., "value": {"stringValue": ...}}]`.
pub fn attribute<'a>(span: &'a Value, key: &str) -> Option<&'a Value> {
    span["attributes"]
        .as_array()?
        .iter()
        .find(|attribute| attribute["key"] == key)
        .map(|attribute| &attribute["value"])
}

/// One event's `taguru.reason` attribute — `taguru.skip`/`.degrade`/
/// `.cache` events all carry the reason this way (ADR 0008 §7).
pub fn event_reason(event: &Value) -> Option<&str> {
    event["attributes"]
        .as_array()?
        .iter()
        .find(|attribute| attribute["key"] == "taguru.reason")
        .and_then(|attribute| attribute["value"]["stringValue"].as_str())
}

/// Indexes a flat [`FakeCollector::spans`] list by id and by name, so a
/// tracing test can walk parent/child relationships without
/// re-implementing the same linear scan in every assertion.
pub struct SpanTree {
    by_id: std::collections::HashMap<String, Value>,
}

impl SpanTree {
    pub fn new(spans: Vec<Value>) -> Self {
        let by_id = spans
            .into_iter()
            .filter_map(|span| {
                let id = span["spanId"].as_str()?.to_string();
                Some((id, span))
            })
            .collect();
        Self { by_id }
    }

    pub fn by_name<'a>(&'a self, name: &str) -> Vec<&'a Value> {
        self.by_id
            .values()
            .filter(|span| span["name"] == name)
            .collect()
    }

    /// The one span named `name` — panics with every span's name
    /// listed when there isn't exactly one, so a failing assertion
    /// names what WAS exported instead of just "not found".
    pub fn one<'a>(&'a self, name: &str) -> &'a Value {
        let matches = self.by_name(name);
        match matches.as_slice() {
            [span] => span,
            _ => panic!(
                "expected exactly one {name:?} span, found {}; exported names: {:?}",
                matches.len(),
                self.by_id.values().map(|s| &s["name"]).collect::<Vec<_>>()
            ),
        }
    }

    /// Every exported span whose `parentSpanId` is `parent`'s own id.
    pub fn children<'a>(&'a self, parent: &Value) -> Vec<&'a Value> {
        let parent_id = parent["spanId"].as_str().unwrap_or_default();
        self.by_id
            .values()
            .filter(|span| span["parentSpanId"] == parent_id)
            .collect()
    }
}

/// A [`FakeCollector`] twin for the router-propagation tests: answers
/// a canned JSON body and records every inbound request's headers, so
/// a test can assert on what the router actually injected/forwarded
/// rather than the collector's own OTLP shape.
pub struct FakeShard {
    pub endpoint: String,
    requests: std::sync::Arc<std::sync::Mutex<Vec<std::collections::HashMap<String, String>>>>,
}

impl FakeShard {
    pub fn start(body: Value) -> Self {
        Self::start_with_status(200, body)
    }

    /// Same as [`Self::start`], but answering every request with
    /// `status` instead of a hardcoded 200 — for tests exercising a
    /// shard that answers with an HTTP error status (a router-side
    /// `"http_error"` shard outcome, not a transport failure).
    pub fn start_with_status(status: u16, body: Value) -> Self {
        Self::start_answering_after(std::time::Duration::ZERO, status, body)
    }

    pub fn start_answering_after(delay: std::time::Duration, status: u16, body: Value) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("shard must bind");
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = requests.clone();
        let body_text = body.to_string();
        spawn_fake_server(listener, move |headers, _body| {
            sink.lock().unwrap().push(headers);
            std::thread::sleep(delay);
            format!(
                "HTTP/1.1 {status} Status\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                body_text.len(),
                body_text
            )
            .into_bytes()
        });
        Self { endpoint, requests }
    }

    /// Every request's headers, in arrival order.
    pub fn requests(&self) -> Vec<std::collections::HashMap<String, String>> {
        self.requests.lock().unwrap().clone()
    }
}

pub struct MuteShard {
    pub endpoint: String,
    answer: std::sync::Arc<std::sync::Mutex<Option<String>>>,
}

impl MuteShard {
    pub fn start() -> Self {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("shard must bind");
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let answer = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
        let script = answer.clone();
        std::thread::spawn(move || {
            let mut left_unanswered = Vec::new();
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let Some(body) = script.lock().unwrap().clone() else {
                    left_unanswered.push(stream);
                    continue;
                };
                if read_http_request(&mut stream).is_some() {
                    let _ = stream.write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    );
                }
            }
        });
        Self { endpoint, answer }
    }

    pub fn answer_every_request_with(&self, body: Value) {
        *self.answer.lock().unwrap() = Some(body.to_string());
    }
}

pub fn sha256_hex_of(text: &str) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write;
    Sha256::digest(text.as_bytes())
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

/// A scratch directory for batch files, separate from any data dir.
pub fn batch_dir(tag: &str) -> PathBuf {
    let dir = common::scratch_dir(&format!("batches-{tag}"));
    std::fs::create_dir_all(&dir).expect("batch dir must be creatable");
    dir
}

/// POST /import with a raw JSONL body (the batch is not a JSON
/// document, so the JSON helpers cannot carry it) and an optional
/// bearer token.
fn post_import_query(
    server: &Server,
    query: &str,
    body: &str,
    token: Option<&str>,
) -> (u16, Value) {
    let mut request = test_agent().post(format!("{}/import{query}", server.base));
    if let Some(token) = token {
        request = request.header("Authorization", format!("Bearer {token}"));
    }
    finish(request.send(body), "POST", "/import")
}

/// A `POST /groups` body: `body`'s fields (none when `None`) with
/// `name` set — what the old `PUT /groups/{name}` carried in its path.
#[allow(dead_code)]
pub fn group_body(name: &str, body: Option<Value>) -> Option<Value> {
    let mut body = body.unwrap_or_else(|| json!({}));
    if let Some(object) = body.as_object_mut() {
        object.insert("name".to_string(), json!(name));
    }
    Some(body)
}

pub fn post_import(server: &Server, body: &str, token: Option<&str>) -> (u16, Value) {
    post_import_query(server, "", body, token)
}

pub fn post_import_dry_run(server: &Server, body: &str, token: Option<&str>) -> (u16, Value) {
    post_import_query(server, "?dry_run=true", body, token)
}
