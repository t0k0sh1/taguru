//! The one HTTP door every remote verb walks through: `taguru
//! calibrate`, `taguru communities`, and the `--url` verbs that
//! follow them (`export`, `compact`, `import` — ADR 0002 §2.1, §7,
//! issue #243) all speak to the server through this module instead
//! of hand-rolling their own client.
//!
//! Three invariants hold for every request this module sends:
//! - The client's own timeout sits above the server's default 30s
//!   request budget, so a server-side timeout answers as itself (a
//!   408 body with words) instead of a client-side cut.
//! - `http_status_as_error(false)` keeps non-2xx responses readable
//!   as bodies instead of turning them into transport errors, so the
//!   server's own error line survives to the caller.
//! - The bearer comes from the same environment variables the server
//!   itself reads — no separate credential story for the client.

use std::time::Duration;

use serde_json::Value;
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, DefaultConnector, NextTimeout, Transport,
};

use crate::config::usage_error;
use crate::env::env_text;

/// The `/health` version-skew preflight's own timeout — short and
/// separate from `Api`'s 35s request budget, since it is a
/// best-effort check that must not delay the real request behind it.
/// Matches `taguru health`'s own precedent for a quick, throwaway
/// probe (src/cli.rs).
const HEALTH_PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(4);

/// The page size the enumeration walk requests explicitly — matches
/// the server's own ceiling (`MAX_MATCH_LIMIT`, src/api.rs), named
/// here instead of guessing at the server's default.
const LIST_PAGE_LIMIT: usize = 1000;

/// Every response this module reads is capped here, explicitly —
/// `ureq::Body::read_to_string()`'s own default (10 MiB, wired into
/// its `MAX_BODY_SIZE`) is otherwise silent and easy to forget about.
/// An envelope response (an association batch, an error body) is
/// small; `export --url`'s raw stream (`Api::get_raw`) is the one
/// exception — a whole `context` in one response, with no server-side
/// ceiling on how large a `context` may grow — so this is sized as a
/// generous safety net against a runaway/malicious server rather than
/// a real business limit. `BodyExceedsLimit` (not a silent truncation)
/// is what a caller sees past it.
const REMOTE_RESPONSE_CAP_BYTES: u64 = 256 * 1024 * 1024;

/// Import batches are packed into request bodies up to this size —
/// comfortably under the server's default 8 MiB body cap.
pub(crate) const IMPORT_CHUNK_BYTES: usize = 2 * 1024 * 1024;

/// Packs whole rendered batches into `POST /import` bodies under
/// [`IMPORT_CHUNK_BYTES`] — a batch is the import format's atom and
/// never splits (ADR 0002 §9), so one batch alone LARGER than the
/// ceiling travels as its own over-sized chunk: the server's body cap
/// (8 MiB default, four times this ceiling) is the authority that
/// refuses it, not a client-side split that would sever the batch's
/// retract-then-apply record set. One packer for `taguru communities`
/// and `taguru consolidation` (issue #752); `import --url`'s own
/// `split_batches` stays separate, slicing request bodies straight
/// out of source-file bytes instead of joining rendered strings.
pub(crate) fn pack_import_chunks(batches: &[String]) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut current = String::new();
    for batch in batches {
        if !current.is_empty() && current.len() + batch.len() + 1 > IMPORT_CHUNK_BYTES {
            chunks.push(std::mem::take(&mut current));
        }
        if !current.is_empty() {
            current.push('\n');
        }
        current.push_str(batch);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// ADR 0002 §7: a URL carrying userinfo (`https://user:token@host/`)
/// is refused — credentials on the command line are readable from
/// `ps` and shell history for the lifetime of the terminal, the exact
/// leak the existing `TAGURU_API_TOKEN` environment variable already
/// avoids. An unparseable `base` is left alone here: that is
/// [`reject_unusable_base`]'s job, so one fault keeps one error
/// surface.
pub(crate) fn reject_userinfo(base: &str) -> Result<(), String> {
    let Ok(url) = url::Url::parse(base) else {
        return Ok(());
    };
    if !url.username().is_empty() || url.password().is_some() {
        return Err(
            "the URL must not carry credentials (user:password@…) — set TAGURU_API_TOKEN \
             (or TAGURU_API_TOKENS) instead"
                .to_string(),
        );
    }
    Ok(())
}

/// Refuses a base URL no request could ever leave on: unparseable, or
/// a scheme `ureq` (the transport underneath [`Api`]) does not speak.
/// `url::Url::parse` alone happily accepts `file://`/`ftp://` and
/// anything else with a well-formed authority, but a non-http(s)
/// scheme would only fail once the request reaches `ureq` — as a
/// transport error (exit 1), exactly the network-problem-shaped
/// message an upfront check exists to avoid for a usage mistake.
/// Every verb entry point calls this before printing anything or
/// touching any file, and maps the message to a usage error (exit 2),
/// the same #248-item-8 pattern `calibrate`/`communities`/`evaluate`/
/// `benchmark search` follow.
pub(crate) fn reject_unusable_base(base: &str) -> Result<(), String> {
    match url::Url::parse(base) {
        Ok(parsed) if matches!(parsed.scheme(), "http" | "https") => Ok(()),
        Ok(parsed) => Err(format!(
            "'{base}' uses '{}', but --url only supports http/https",
            parsed.scheme()
        )),
        Err(_) => Err(format!("'{base}' is not a usable base URL")),
    }
}

/// A failure from the envelope surface, with 404 told apart — "no
/// artifact yet" is a first-run state, not an error.
pub(crate) enum ApiFailure {
    /// `code` is the envelope's own stable `ErrorCode` string
    /// (`src/api.rs`'s wire vocabulary) when the body carried one.
    /// `evaluate`'s citation locator check (#275) needs to tell
    /// `no_source` apart from `no_paragraph` — both answer 404
    /// (`src/api.rs:199-203`), so a caller reading only `message` cannot
    /// distinguish them without fragile prose matching.
    NotFound {
        code: Option<String>,
        message: String,
    },
    Other(String),
}

impl ApiFailure {
    pub(crate) fn into_message(self) -> String {
        match self {
            ApiFailure::NotFound { message, .. } | ApiFailure::Other(message) => message,
        }
    }
}

/// One `POST /import` chunk's failure, with the shapes `import --url`
/// (#247) must tell apart, ADR 0002 §9: a 413 is a pre-application
/// refusal safe to adapt to (halve and resend); a transport failure
/// leaves which chunk landed ambiguous (§8's "connection lost after
/// chunk N/M" message); a malformed base URL means no request was
/// ever attempted, so it must not read like a lost connection either;
/// anything else is the server's own refusal, whose envelope may
/// carry `integrity`/`durable_batches` (issue #182) worth surfacing
/// verbatim.
#[cfg_attr(test, derive(Debug))]
pub(crate) enum ImportFailure {
    /// 413 — refused before applying anything (src/api/import.rs:371),
    /// which is what makes halving the chunk and resending safe.
    TooLarge(String),
    /// The request itself did not complete — which chunk (if any)
    /// landed is unknown, not merely "assume it failed."
    Transport(String),
    /// The URL could never be built (a malformed base) — no request
    /// was ever attempted, so this must not read to the caller as a
    /// lost connection with some ambiguous chunk left to resume.
    InvalidUrl(String),
    /// Any other non-200: the parsed envelope rides along so the
    /// caller can read `code`/`integrity`/`durable_batches` without a
    /// second round trip.
    Refused {
        status: u16,
        message: String,
        body: Value,
    },
}

impl ImportFailure {
    pub(crate) fn into_message(self) -> String {
        match self {
            Self::TooLarge(message) | Self::Transport(message) | Self::InvalidUrl(message) => {
                message
            }
            Self::Refused { message, .. } => message,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ContextPresence {
    Exists,
    Gone,
    HiddenByGrant,
}

/// One `GET /groups` row, the fields a CLI verb reads off it — the
/// membership lists stay behind (`export --url` fetches each `group`'s
/// whole record through its own export endpoint).
#[derive(Debug, PartialEq)]
pub(crate) struct GroupRow {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) description: String,
}

#[derive(Debug)]
struct AnswerAfterFailedSendConnector;

impl<In: Transport> Connector<In> for AnswerAfterFailedSendConnector {
    type Out = AnswerAfterFailedSend<In>;

    fn connect(
        &self,
        _: &ConnectionDetails,
        chained: Option<In>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        Ok(chained.map(AnswerAfterFailedSend::over))
    }
}

/// A server that refuses a request by its head (a 413 for a body over
/// its cap) answers and closes while the body is still being written,
/// so the write fails although the answer is already there to read.
/// This transport keeps the request going after a failed write: the
/// answer is read when one arrived, and the write's own error is
/// reported when none did.
#[derive(Debug)]
struct AnswerAfterFailedSend<T> {
    transport: T,
    send_failed: bool,
    unanswered_send_failure: Option<std::io::Error>,
}

impl<T> AnswerAfterFailedSend<T> {
    fn over(transport: T) -> Self {
        Self {
            transport,
            send_failed: false,
            unanswered_send_failure: None,
        }
    }
}

impl<T: Transport> Transport for AnswerAfterFailedSend<T> {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.transport.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        if self.send_failed {
            return Ok(());
        }
        match self.transport.transmit_output(amount, timeout) {
            Err(ureq::Error::Io(failure)) => {
                self.send_failed = true;
                let answer_began = !self.transport.buffers().input().is_empty();
                self.unanswered_send_failure = (!answer_began).then_some(failure);
                Ok(())
            }
            sent => sent,
        }
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        match self.transport.await_input(timeout) {
            Ok(true) => {
                self.unanswered_send_failure = None;
                Ok(true)
            }
            unanswered @ (Ok(false) | Err(ureq::Error::Io(_))) => {
                match self.unanswered_send_failure.take() {
                    Some(send_failure) => Err(ureq::Error::Io(send_failure)),
                    None => unanswered,
                }
            }
            read => read,
        }
    }

    fn is_open(&mut self) -> bool {
        !self.send_failed && self.transport.is_open()
    }

    fn is_tls(&self) -> bool {
        self.transport.is_tls()
    }
}

/// The one HTTP door: bearer attached when the environment holds one,
/// 200 unwrapped to `result`, anything else an error message carrying
/// the server's own words.
pub(crate) struct Api {
    agent: ureq::Agent,
    // calibrate's report echoes the target it measured, so this stays
    // a field callers can read rather than a private detail.
    pub(crate) base: String,
    token: Option<String>,
}

impl Api {
    pub(crate) fn new(base: String) -> Self {
        Self {
            // Above the server's default 30s request budget, so a
            // server-side timeout answers as itself (a 408 body with
            // words) instead of a client-side cut.
            agent: ureq::Agent::with_parts(
                ureq::Agent::config_builder()
                    .timeout_global(Some(Duration::from_secs(35)))
                    .http_status_as_error(false)
                    .max_redirects(0)
                    .build(),
                DefaultConnector::new().chain(AnswerAfterFailedSendConnector),
                DefaultResolver::default(),
            ),
            base,
            token: bearer_token().unwrap_or_else(|message| usage_error(&message)),
        }
    }

    /// Percent-encodes each path segment through the url crate —
    /// `context` names are operator strings and 日本語 names must
    /// address the same `context` the server stores.
    fn url(&self, segments: &[&str]) -> Result<String, String> {
        self.url_with_query(segments, &[])
    }

    /// Same as [`Api::url`], with query pairs appended — the
    /// enumeration walk's `limit`/`after` keyset paging is the only
    /// caller today.
    fn url_with_query(&self, segments: &[&str], query: &[(&str, &str)]) -> Result<String, String> {
        let mut url = url::Url::parse(&self.base)
            .map_err(|error| format!("'{}' is not a usable base URL: {error}", self.base))?;
        url.path_segments_mut()
            .map_err(|()| format!("'{}' cannot carry a path", self.base))?
            .extend(segments);
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        Ok(url.to_string())
    }

    /// Attaches the bearer header when the environment holds one.
    /// Generic over ureq's request-builder typestate so every verb —
    /// GET without a body, POST with one — can share it.
    fn bearer<B>(&self, request: ureq::RequestBuilder<B>) -> ureq::RequestBuilder<B> {
        match &self.token {
            Some(token) => request.header("Authorization", format!("Bearer {token}")),
            None => request,
        }
    }

    /// GET returning the raw body — the analysis stream is JSON
    /// Lines, not the envelope.
    pub(crate) fn get_raw(&self, segments: &[&str]) -> Result<String, String> {
        let url = self.url(segments)?;
        let request = self.bearer(self.agent.get(&url));
        let mut response = request.call().map_err(|error| format!("{url}: {error}"))?;
        let status = response.status().as_u16();
        let retry_after = retry_after_header(&response);
        let text = response
            .body_mut()
            .with_config()
            .limit(REMOTE_RESPONSE_CAP_BYTES)
            .read_to_string()
            .map_err(|error| format!("{url}: unreadable response: {error}"))?;
        if status != 200 {
            let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            return Err(status_error(
                status,
                &parsed,
                &text,
                &url,
                retry_after.as_deref(),
            ));
        }
        Ok(text)
    }

    pub(crate) fn get_envelope(&self, segments: &[&str]) -> Result<Value, ApiFailure> {
        let url = self.url(segments).map_err(ApiFailure::Other)?;
        let request = self.bearer(self.agent.get(&url));
        finish(request.call(), &url)
    }

    pub(crate) fn post_envelope(
        &self,
        segments: &[&str],
        body: &Value,
    ) -> Result<Value, ApiFailure> {
        let url = self.url(segments).map_err(ApiFailure::Other)?;
        let request = self.bearer(
            self.agent
                .post(&url)
                .header("Content-Type", "application/json"),
        );
        finish(request.send(body.to_string().as_str()), &url)
    }

    /// Message-only view of [`Api::get_envelope`], for callers that
    /// don't tell 404 apart from any other failure.
    pub(crate) fn get(&self, segments: &[&str]) -> Result<Value, String> {
        self.get_envelope(segments)
            .map_err(ApiFailure::into_message)
    }

    pub(crate) fn context_presence(&self, id: &str) -> Result<ContextPresence, String> {
        let url = self.url(&["contexts", id])?;
        let response = self.bearer(self.agent.get(&url)).call();
        let hidden_by_grant = response
            .as_ref()
            .is_ok_and(|response| response.status() == 403);
        if hidden_by_grant {
            return Ok(ContextPresence::HiddenByGrant);
        }
        match finish(response, &url) {
            Ok(_) => Ok(ContextPresence::Exists),
            Err(ApiFailure::NotFound { code, .. }) if code.as_deref() == Some("no_context") => {
                Ok(ContextPresence::Gone)
            }
            Err(failure) => Err(failure.into_message()),
        }
    }

    pub(crate) fn group_exists(&self, id: &str) -> Result<bool, String> {
        match self.get_envelope(&["groups", id]) {
            Ok(_) => Ok(true),
            Err(ApiFailure::NotFound { code, .. }) if code.as_deref() == Some("no_group") => {
                Ok(false)
            }
            Err(failure) => Err(failure.into_message()),
        }
    }

    /// Message-only view of [`Api::post_envelope`], for callers that
    /// don't tell 404 apart from any other failure.
    pub(crate) fn post(&self, segments: &[&str], body: &Value) -> Result<Value, String> {
        self.post_envelope(segments, body)
            .map_err(ApiFailure::into_message)
    }

    /// [`Api::get`] with query pairs appended to the request.
    ///
    /// `pub(crate)`: `evaluate` (#273) keyset-walks
    /// `GET /contexts/{id}/sources` itself — its `limit`/`after` shape
    /// does not fit [`Api::list_group_rows`], which assumes each page item
    /// is an object carrying `id` and `name`; `sources` pages a bare
    /// string array instead. No new HTTP client code, per ADR 0004 §11.
    pub(crate) fn get_with_query(
        &self,
        segments: &[&str],
        query: &[(&str, &str)],
    ) -> Result<Value, String> {
        let url = self.url_with_query(segments, query)?;
        let request = self.bearer(self.agent.get(&url));
        finish(request.call(), &url).map_err(ApiFailure::into_message)
    }

    /// Every `group` of `GET /groups` as a [`GroupRow`], keyset-walked
    /// with the server's own page size — the enumeration step
    /// `export --url` needs before it can call each `group`'s own
    /// export endpoint (`/groups/{id}/export`, #995), and the listing
    /// `taguru groups` prints (#997).
    pub(crate) fn list_group_rows(&self) -> Result<Vec<GroupRow>, String> {
        self.list_group_rows_paged(LIST_PAGE_LIMIT)
    }

    /// [`Api::list_group_rows`] with an explicit page size, split out so
    /// a test can walk several pages (including a short-but-nonempty
    /// page that must NOT end the walk, only an empty one does — and
    /// the non-advancing-cursor guard) without provisioning thousands
    /// of `groups` to cross the real ceiling.
    ///
    /// The directory sorts by `(name, id)` — names are not unique (ADR
    /// 0050) — so the cursor is the pair, as for `GET /contexts`.
    fn list_group_rows_paged(&self, page: usize) -> Result<Vec<GroupRow>, String> {
        let mut rows = Vec::new();
        let mut after: Option<(String, String)> = None;
        loop {
            let limit = page.to_string();
            let mut query: Vec<(&str, &str)> = vec![("limit", limit.as_str())];
            if let Some((cursor_name, cursor_id)) = after.as_ref() {
                query.push(("after", cursor_name.as_str()));
                query.push(("after_id", cursor_id.as_str()));
            }
            let body = self.get_with_query(&["groups"], &query)?;
            let items = body["groups"]
                .as_array()
                .ok_or_else(|| format!("{}: not a taguru groups page", self.base))?;
            let mut page_rows = Vec::with_capacity(items.len());
            for item in items {
                let field = |key: &str| {
                    item[key].as_str().map(str::to_string).ok_or_else(|| {
                        format!("{}: a groups entry is missing its {key}", self.base)
                    })
                };
                page_rows.push(GroupRow {
                    id: field("id")?,
                    name: field("name")?,
                    description: field("description")?,
                });
            }
            let page_len = page_rows.len();
            // Checked against the FIRST row, not the last: a page is
            // internally sorted ascending, so first > cursor already
            // proves every row in the page cleared it. Checking only
            // the last row would miss a page that partially overlaps
            // the previous one (cursor "b", page ["a", "c"]) — first >
            // cursor fails there, catching the would-be duplicate "a".
            if let (Some((cursor_name, cursor_id)), Some(first)) =
                (after.as_ref(), page_rows.first())
                && (first.name.as_str(), first.id.as_str())
                    <= (cursor_name.as_str(), cursor_id.as_str())
            {
                return Err(format!(
                    "the server's groups page did not advance past '{cursor_name}'"
                ));
            }
            after = page_rows
                .last()
                .map(|row| (row.name.clone(), row.id.clone()));
            rows.extend(page_rows);
            // Only an EMPTY page marks the end — `after` is left
            // behind by every non-empty page. A page shorter than
            // `limit` is not a signal to stop: a delete racing the
            // server's seek may answer a short-but-nonempty page with
            // more rows still after it, and `export --url`'s
            // enumeration must not drop any.
            if page_len == 0 {
                break;
            }
        }
        Ok(rows)
    }

    /// Every row of `GET /contexts`, keyset-walked the same way
    /// [`Api::list_group_rows`] walks `"groups"` but decoded
    /// whole — `compact --dry-run --url` (issue #371) needs each row's
    /// `stats` (`dead_edges`, `associations`, `arena_slack`, …), which
    /// a bare name throws away. `GET /contexts` already carries them
    /// per row, so no new server surface is required.
    ///
    /// `contexts`-only: `GET /groups` rows don't decode as
    /// [`crate::registry::DirectoryEntry`] (no `stats`/`usage`) — a
    /// caller enumerating `groups` uses [`Api::list_group_rows`].
    pub(crate) fn list_context_entries(
        &self,
    ) -> Result<Vec<crate::registry::DirectoryEntry>, String> {
        self.list_context_entries_paged(LIST_PAGE_LIMIT)
    }

    /// [`Api::list_context_entries`] with an explicit page size — same
    /// split-out-for-testing reason as [`Api::list_group_rows_paged`].
    fn list_context_entries_paged(
        &self,
        page: usize,
    ) -> Result<Vec<crate::registry::DirectoryEntry>, String> {
        let mut rows = Vec::new();
        let mut after: Option<(String, String)> = None;
        loop {
            let limit = page.to_string();
            let mut query: Vec<(&str, &str)> = vec![("limit", limit.as_str())];
            if let Some((cursor_name, cursor_id)) = after.as_ref() {
                query.push(("after", cursor_name.as_str()));
                query.push(("after_id", cursor_id.as_str()));
            }
            let body = self.get_with_query(&["contexts"], &query)?;
            let items = body["contexts"]
                .as_array()
                .ok_or_else(|| format!("{}: not a taguru contexts page", self.base))?;
            let mut page_rows = Vec::with_capacity(items.len());
            for item in items {
                let entry: crate::registry::DirectoryEntry = serde_json::from_value(item.clone())
                    .map_err(|error| {
                    format!("{}: a contexts entry did not decode: {error}", self.base)
                })?;
                page_rows.push(entry);
            }
            let page_len = page_rows.len();
            // Same first-vs-cursor advancement check `list_group_rows_paged`
            // runs — see its comment for why the first row, not the
            // last, is the one compared. The directory sorts by
            // `(name, id)` (names are not unique, #964), so the
            // cursor and the comparison both carry the pair.
            if let (Some((cursor_name, cursor_id)), Some(first)) =
                (after.as_ref(), page_rows.first())
                && (first.name.as_str(), first.id.as_str())
                    <= (cursor_name.as_str(), cursor_id.as_str())
            {
                return Err(format!(
                    "the server's contexts page did not advance past '{cursor_name}'"
                ));
            }
            after = page_rows
                .last()
                .map(|entry| (entry.name.clone(), entry.id.clone()));
            rows.extend(page_rows);
            // Only an EMPTY page marks the end — see
            // `list_group_rows_paged`'s comment for why a short-but-nonempty
            // page must not stop the walk.
            if page_len == 0 {
                break;
            }
        }
        Ok(rows)
    }

    /// The id behind one display name, read off the full directory
    /// walk — the name-boundary helper for CLI verbs whose inputs are
    /// still names (group members, derived-artifact names) while the
    /// paths they build take ids (#964). `Ok(None)` when nothing
    /// carries the name; an error when several `contexts` do — the
    /// caller cannot pick one, and the message hands over the ids so
    /// the operator can.
    pub(crate) fn context_id_by_name(&self, name: &str) -> Result<Option<String>, String> {
        let matches: Vec<String> = self
            .list_context_entries()?
            .into_iter()
            .filter(|entry| entry.name == name)
            .map(|entry| entry.id)
            .collect();
        match matches.as_slice() {
            [] => Ok(None),
            [id] => Ok(Some(id.clone())),
            several => Err(format!(
                "context name '{name}' is ambiguous: {} contexts share it ({}) — pass the id",
                several.len(),
                several.join(", ")
            )),
        }
    }

    /// One `POST /import` request carrying a pack of whole batches —
    /// the coarse view for callers that don't need to tell a 413 apart
    /// from any other refusal. `import --url` (#247) uses
    /// [`Api::import_chunk`] instead, which does.
    pub(crate) fn import(&self, stream: &str) -> Result<(), String> {
        self.import_chunk(stream, false)
            .map(|_| ())
            .map_err(ImportFailure::into_message)
    }

    /// One `POST /import` request, `?dry_run=true` appended when
    /// `dry_run` is set — the structured view `import --url` (#247)
    /// needs to adapt to a 413 (halve and resend, ADR 0002 §9) and to
    /// report a mid-stream refusal's `integrity`/`durable_batches`
    /// envelope fields, neither of which the message-only [`Api::import`]
    /// can distinguish.
    pub(crate) fn import_chunk(&self, stream: &str, dry_run: bool) -> Result<Value, ImportFailure> {
        let query: &[(&str, &str)] = if dry_run { &[("dry_run", "true")] } else { &[] };
        let url = self
            .url_with_query(&["import"], query)
            .map_err(ImportFailure::InvalidUrl)?;
        // `Expect: 100-continue` (RFC 9110 §10.1.1): ureq waits up to 1s
        // for either "100 Continue" or a final status before writing the
        // body at all. A chunk can be a few MiB, and every real-world
        // "body too large" front door (nginx `client_max_body_size`, an
        // ALB) answers a too-large `Content-Length` with 413 during that
        // wait, closing the connection without ever reading the body —
        // which is exactly what makes the 413 safe to adapt to (ADR 0002
        // §9). Without this header the write races the front door's
        // rejection: the body starts flowing immediately, the 413 lands
        // mid-write, and reading it is left to [`AnswerAfterFailedSend`],
        // after an upload nobody reads. A server that ignores
        // the header (or answers 100-continue right away, as this
        // server's own axum stack does for a body within its cap) costs
        // at most that 1s wait, once
        // per chunk — `import --url` is a deliberate, infrequent CLI
        // invocation, not a hot path.
        let request = self.bearer(
            self.agent
                .post(&url)
                .header("Content-Type", "application/x-ndjson")
                .header("Expect", "100-continue"),
        );
        let mut response = request
            .send(stream)
            .map_err(|error| ImportFailure::Transport(format!("{url}: {error}")))?;
        let status = response.status().as_u16();
        let retry_after = retry_after_header(&response);
        let text = match response
            .body_mut()
            .with_config()
            .limit(REMOTE_RESPONSE_CAP_BYTES)
            .read_to_string()
        {
            Ok(text) => text,
            Err(error) if status == 413 => format!("the answer's body was unreadable: {error}"),
            Err(error) => {
                return Err(ImportFailure::Transport(format!(
                    "{url}: unreadable response: {error}"
                )));
            }
        };
        let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if status == 413 {
            return Err(ImportFailure::TooLarge(status_error(
                status,
                &parsed,
                &text,
                &url,
                retry_after.as_deref(),
            )));
        }
        if status != 200 {
            return Err(ImportFailure::Refused {
                status,
                message: status_error(status, &parsed, &text, &url, retry_after.as_deref()),
                body: parsed,
            });
        }
        if !parsed
            .as_object()
            .is_some_and(|body| body.contains_key("result"))
        {
            return Err(ImportFailure::Refused {
                status,
                message: format!("{url}: not a taguru response: {}", text.trim()),
                body: parsed,
            });
        }
        Ok(parsed["result"].clone())
    }

    /// One `GET /health`, formatted as a version-skew warning. `None`
    /// on a transport error, a non-200 status, or a body that carries
    /// nothing comparable — the verb's own first request reproduces
    /// any real fault with a better message than a guess made here
    /// would. Runs on its own short timeout rather than `Api`'s 35s
    /// request budget: this is a best-effort preflight, not the real
    /// request, and a stalled or unreachable server should cost it a
    /// few seconds, not most of a minute, before the caller's actual
    /// request gets a turn.
    fn version_skew_line(&self, verb: &str) -> Option<String> {
        let url = self.url(&["health"]).ok()?;
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(HEALTH_PREFLIGHT_TIMEOUT))
            .http_status_as_error(false)
            .max_redirects(0)
            .build()
            .into();
        let mut response = self.bearer(agent.get(&url)).call().ok()?;
        if response.status().as_u16() != 200 {
            return None;
        }
        let body = response
            .body_mut()
            .with_config()
            .limit(REMOTE_RESPONSE_CAP_BYTES)
            .read_to_string()
            .ok()?;
        skew_warning(verb, &self.base, env!("CARGO_PKG_VERSION"), &body)
    }

    /// The ADR 0002 §10 preflight for the dual-mode verbs: one
    /// `/health` read, one stderr line when the server's minor version
    /// differs from this CLI's — never a blocker, since a replica
    /// mid-rollout legitimately runs a different minor than its
    /// writer for a while. Wired in by `export --url` (#245) and
    /// `compact --url` (#246); `import --url` (#247) calls the same
    /// method.
    pub(crate) fn warn_on_version_skew(&self, verb: &str) {
        if let Some(line) = self.version_skew_line(verb) {
            eprintln!("{line}");
        }
    }

    /// One `GET /version`, read for its `record_formats` array only.
    /// `/version` is auth-exempt (`PROBE_EXEMPT`), but the bearer rides
    /// along anyway — matches every other request this module sends.
    /// The three outcomes are kept apart because
    /// [`Api::record_format_refusal`] acts on them differently: a
    /// server that answered but names no readable list, a server that
    /// could not be asked, and a list.
    fn record_formats(&self) -> RecordFormats {
        let url = match self.url(&["version"]) {
            Ok(url) => url,
            Err(error) => return RecordFormats::Unavailable(error),
        };
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(HEALTH_PREFLIGHT_TIMEOUT))
            .http_status_as_error(false)
            .max_redirects(0)
            .build()
            .into();
        let mut response = match self.bearer(agent.get(&url)).call() {
            Ok(response) => response,
            Err(error) => return RecordFormats::Unavailable(error.to_string()),
        };
        let status = response.status().as_u16();
        if status != 200 {
            return RecordFormats::Unavailable(format!("GET /version answered {status}"));
        }
        let body = match response
            .body_mut()
            .with_config()
            .limit(REMOTE_RESPONSE_CAP_BYTES)
            .read_to_string()
        {
            Ok(body) => body,
            Err(error) => {
                return RecordFormats::Unavailable(format!(
                    "GET /version body could not be read: {error}"
                ));
            }
        };
        let value: Value = match serde_json::from_str(&body) {
            Ok(value) => value,
            Err(error) => {
                return RecordFormats::Unavailable(format!("GET /version is not JSON: {error}"));
            }
        };
        // All-or-nothing: `filter_map` would silently drop a malformed
        // element (e.g. a stray number in the array), which could turn
        // `["2026-11-13", 7]` into a false `["2026-11-13"]` match this
        // CLI reads as "the server carries only that format" instead of
        // "this capability array is malformed" — the latter is treated
        // like an absent key (the server names no readable list) rather
        // than a guess built on a partial read.
        let list = value
            .get("record_formats")
            .and_then(Value::as_array)
            .and_then(|formats| {
                formats
                    .iter()
                    .map(|format| format.as_str().map(str::to_string))
                    .collect::<Option<Vec<String>>>()
            });
        match list {
            Some(formats) => RecordFormats::Reported(formats),
            None => RecordFormats::Absent,
        }
    }

    /// The record-format preflight `import --url` and `export --url`
    /// both run before a byte moves (ADR 0044): every record either
    /// verb carries — source headers, `group` and `schema` records —
    /// follows one format revision, so the peer must read (import) or
    /// write (export) this build's. `Some(message)` refuses. An
    /// ABSENT `record_formats` refuses too: it names a release before
    /// this dimension existed, whose files this build does not read and
    /// which does not read this build's — letting the verb proceed
    /// would only turn that into a "not a source file header" refusal
    /// further along. A `/version` that could not be read at all (a
    /// connection failure, a non-200, a body that is not JSON) is NOT
    /// an absence: the check is skipped with one warning naming the
    /// cause, and the verb's own request produces the real fault —
    /// same posture as the skew warning. `verb` is `"import"` or
    /// `"export"`, for the messages only.
    pub(crate) fn record_format_refusal(&self, verb: &str) -> Option<String> {
        let mine = crate::format::FORMAT_VERSION;
        let outcome = if verb == "export" {
            "nothing was fetched"
        } else {
            "nothing was sent"
        };
        match self.record_formats() {
            RecordFormats::Reported(formats) if formats.iter().any(|format| format == mine) => None,
            RecordFormats::Reported(formats) => Some(format!(
                "taguru: {verb}: this CLI reads and writes record format {mine} but the \
                 server at {} reports {formats:?} — {outcome}; the two are different \
                 releases, upgrade the older one",
                self.base
            )),
            RecordFormats::Absent => Some(format!(
                "taguru: {verb}: this CLI reads and writes record format {mine} but the \
                 server at {} does not report a record_formats — {outcome}; upgrade the \
                 server",
                self.base
            )),
            RecordFormats::Unavailable(reason) => {
                eprintln!(
                    "taguru: {verb}: warning: could not read GET /version at {} ({reason}) — \
                     the record-format check was skipped",
                    self.base
                );
                None
            }
        }
    }
}

/// What one `GET /version` said about the record format, as
/// [`Api::record_format_refusal`] needs to tell the cases apart.
#[derive(Debug, PartialEq)]
enum RecordFormats {
    /// A 200 with a `record_formats` array of strings.
    Reported(Vec<String>),
    /// A 200 JSON object without a readable `record_formats` — the key
    /// missing, not an array, or an array with a non-string element.
    Absent,
    /// `/version` could not be asked or did not answer 200 JSON; the
    /// reason, for the warning.
    Unavailable(String),
}

/// The `(major, minor)` prefix of a version string; `None` when it
/// does not lead with two dot-separated integers. A pre-release
/// suffix on the second component (`"0.5.0-rc.1"`) still parses —
/// only the first two dot-separated pieces are read.
fn major_minor(version: &str) -> Option<(u64, u64)> {
    let mut parts = version.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    Some((major, minor))
}

/// The one-line warning a version skew earns; `None` when there is
/// nothing trustworthy to compare. `health_body` is `/health`'s raw
/// 200 body: a JSON object carrying `version` compares major.minor
/// against this CLI's own; the literal text `ok` names a pre-0.5
/// server — skewed by definition, since this warning mechanism first
/// ships in 0.5 — and anything else (no `version` field, an
/// unparseable version, a body that isn't JSON or `ok`) is skipped
/// rather than guessed at.
fn skew_warning(verb: &str, base: &str, cli: &str, health_body: &str) -> Option<String> {
    let trimmed = health_body.trim();
    if trimmed == "ok" {
        return Some(format!(
            "taguru: {verb}: warning: this CLI is {cli} but the server at {base} answers \
             /health as a pre-0.5 server — minor versions differ, and pre-1.0 a minor may \
             change response shapes; continuing anyway"
        ));
    }
    let server: Value = serde_json::from_str(trimmed).ok()?;
    let server_version = server["version"].as_str()?;
    if major_minor(cli)? == major_minor(server_version)? {
        return None;
    }
    Some(format!(
        "taguru: {verb}: warning: this CLI is {cli} but the server at {base} runs \
         {server_version} — minor versions differ, and pre-1.0 a minor may change response \
         shapes; continuing anyway"
    ))
}

/// Formats a non-2xx response the way the server would want it read:
/// its own `error` field if the body carries one, otherwise the
/// trimmed body itself, plus `Retry-After` when the response carried
/// one — a heavy-ops or maintenance shed (503) and a rate limit (429)
/// both set it (`src/limits.rs`). ADR 0002 §8: displayed for the
/// operator to act on, never acted on by the client itself, so the
/// value is shown exactly as the server sent it (delta-seconds or an
/// HTTP-date, unparsed either way). Shared by [`finish`] and
/// [`Api::get_raw`] so the two error surfaces can't drift apart.
fn status_error(
    status: u16,
    parsed: &Value,
    text: &str,
    url: &str,
    retry_after: Option<&str>,
) -> String {
    let message = parsed["error"].as_str().unwrap_or(text.trim());
    match retry_after {
        Some(value) => format!("{url} answered {status}: {message} (Retry-After: {value})"),
        None => format!("{url} answered {status}: {message}"),
    }
}

/// The `Retry-After` header's raw value, when the response carried
/// one — read before the body so a caller free to consume the body
/// afterward without losing it.
fn retry_after_header(response: &ureq::http::Response<ureq::Body>) -> Option<String> {
    response
        .headers()
        .get(ureq::http::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

/// Unwraps one envelope response: 200 hands back `result`, 404 comes
/// apart as [`ApiFailure::NotFound`], anything else carries the
/// server's own words.
fn finish(
    response: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    url: &str,
) -> Result<Value, ApiFailure> {
    let mut response = response.map_err(|error| ApiFailure::Other(format!("{url}: {error}")))?;
    let status = response.status().as_u16();
    let retry_after = retry_after_header(&response);
    let text = response
        .body_mut()
        .with_config()
        .limit(REMOTE_RESPONSE_CAP_BYTES)
        .read_to_string()
        .map_err(|error| ApiFailure::Other(format!("{url}: unreadable response: {error}")))?;
    let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    if status != 200 {
        let message = status_error(status, &parsed, &text, url, retry_after.as_deref());
        return Err(if status == 404 {
            ApiFailure::NotFound {
                code: parsed["code"].as_str().map(str::to_string),
                message,
            }
        } else {
            ApiFailure::Other(message)
        });
    }
    // Keys off the parsed object itself — a substring search over the
    // raw text would also match "result" appearing inside a nested
    // value (e.g. `{"data":{"result":"nested"}}`), letting a
    // non-envelope response through as an accidental `Ok(Null)`.
    if !parsed
        .as_object()
        .is_some_and(|body| body.contains_key("result"))
    {
        return Err(ApiFailure::Other(format!(
            "{url}: not a taguru response: {}",
            text.trim()
        )));
    }
    Ok(parsed["result"].clone())
}

/// The bearer the server would accept, read the way the server reads
/// it: `TAGURU_API_TOKEN` outright, else the first `name:token` entry
/// of `TAGURU_API_TOKENS`. `None` = an unauthenticated server.
/// Crate-visible: every remote verb authenticates the same way — the
/// same variables the server reads.
pub(crate) fn bearer_token() -> Result<Option<String>, String> {
    if let Some(token) = env_text("TAGURU_API_TOKEN")? {
        let token = token.trim();
        if !token.is_empty() {
            return Ok(Some(token.to_string()));
        }
    }
    Ok(env_text("TAGURU_API_TOKENS")?.and_then(|ring| token_from_ring(&ring)))
}

/// The first `name:token` entry of a keyring that carries a token —
/// the parsing half of [`bearer_token`], pulled out so a test can
/// exercise it directly instead of pinning a copy of the logic.
fn token_from_ring(ring: &str) -> Option<String> {
    ring.split(',').find_map(|entry| {
        let (_, token) = entry.trim().split_once(':')?;
        let token = token.trim();
        (!token.is_empty()).then(|| token.to_string())
    })
}

/// The URL a remote verb targets when none is given: TAGURU_ADDR,
/// with an unspecified bind address read as its loopback — 0.0.0.0 is
/// reachable at 127.0.0.1 from inside the same network namespace, and
/// inside the namespace is exactly where a HEALTHCHECK runs.
///
/// Errs when that resolves to port 0: TAGURU_ADDR documents port 0 as
/// "pick free" (the OS assigns an ephemeral port at bind time), but
/// that assignment is invisible to a second, later process — probing
/// port 0 itself always fails, reporting a healthy server unhealthy
/// forever rather than just once.
///
/// One rule for "which server does a CLI verb mean": `health`,
/// `calibrate`, `communities`, `evaluate`, and `benchmark` all resolve
/// their target through this. Lives here rather than in cli.rs — its
/// original home — because these callers are exactly this module's
/// clientele, and cli.rs is the verb dispatcher whose inclusion drags
/// every verb's module with it (the taguru-code dual-inclusion trim,
/// issue #443 item 3, is what moved it).
pub(crate) fn default_base_url() -> Result<String, String> {
    let addr = std::env::var("TAGURU_ADDR").unwrap_or_else(|_| "127.0.0.1:8248".to_string());
    base_url_for(&addr)
}

fn base_url_for(addr: &str) -> Result<String, String> {
    let loopback = loopback_of(addr);
    if loopback.ends_with(":0") {
        return Err(format!(
            "TAGURU_ADDR ({addr}) binds to port 0 (OS-assigned) — the actual port \
             can't be discovered from here; pass the server's real URL explicitly: \
             'taguru health http://host:PORT'"
        ));
    }
    Ok(format!("http://{loopback}"))
}

fn loopback_of(addr: &str) -> String {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
    match addr.parse::<SocketAddr>() {
        Ok(mut socket) if socket.ip().is_unspecified() => {
            socket.set_ip(match socket.ip() {
                IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
                IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
            });
            socket.to_string()
        }
        _ => addr.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};

    use serde_json::json;

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use ureq::unversioned::transport::{Buffers, LazyBuffers, NextTimeout, Transport};

    use super::{
        AnswerAfterFailedSend, Api, ContextPresence, GroupRow, IMPORT_CHUNK_BYTES, ImportFailure,
        REMOTE_RESPONSE_CAP_BYTES, RecordFormats, base_url_for, loopback_of, pack_import_chunks,
        reject_unusable_base, reject_userinfo, skew_warning, token_from_ring,
    };

    #[test]
    fn an_unspecified_bind_address_probes_via_loopback() {
        assert_eq!(loopback_of("0.0.0.0:8248"), "127.0.0.1:8248");
        assert_eq!(loopback_of("[::]:8248"), "[::1]:8248");
        assert_eq!(loopback_of("127.0.0.1:8248"), "127.0.0.1:8248");
        // A CONCRETE non-loopback address passes through untouched —
        // only the unspecified binds above are rewritten (#753).
        assert_eq!(loopback_of("192.168.1.5:8248"), "192.168.1.5:8248");
        // Hostnames don't parse as socket addresses; pass them through.
        assert_eq!(loopback_of("localhost:8248"), "localhost:8248");
    }

    #[test]
    fn a_port_0_bind_address_refuses_to_guess_the_real_port() {
        let error =
            base_url_for("0.0.0.0:0").expect_err("port 0 cannot resolve to a probeable URL");
        assert!(error.contains("port 0"), "{error}");
        // A concrete port still resolves normally.
        assert_eq!(
            base_url_for("0.0.0.0:8248").unwrap(),
            "http://127.0.0.1:8248"
        );
    }

    #[test]
    fn the_first_keyring_entry_serves_as_the_bearer() {
        assert_eq!(
            token_from_ring("ci:tokA,laptop:tokB"),
            Some("tokA".to_string())
        );
        // an entry without a token falls through to the next one
        assert_eq!(
            token_from_ring("ci: ,laptop:tokB"),
            Some("tokB".to_string())
        );
        assert_eq!(token_from_ring("nocolon"), None);
    }

    #[test]
    fn skew_warning_fires_only_on_a_real_minor_or_major_difference() {
        // same minor: nothing to say
        assert_eq!(
            skew_warning("import", "http://h", "0.4.0", r#"{"version":"0.4.0"}"#),
            None
        );
        // patch-only difference is still the same minor
        assert_eq!(
            skew_warning("import", "http://h", "0.4.0", r#"{"version":"0.4.9"}"#),
            None
        );
        // pre-release suffixes still parse down to (major, minor)
        assert_eq!(
            skew_warning("import", "http://h", "0.5.0-rc.1", r#"{"version":"0.5.0"}"#),
            None
        );

        // a minor difference warns, naming both versions, the base, and the verb
        let line = skew_warning("import", "http://h", "0.5.0", r#"{"version":"0.4.0"}"#)
            .expect("0.4 vs 0.5 is a minor skew");
        assert!(line.starts_with("taguru: import: warning:"), "{line}");
        assert!(line.contains("0.5.0") && line.contains("0.4.0") && line.contains("http://h"));

        // a major difference is a fortiori a skew
        assert!(skew_warning("import", "http://h", "1.4.0", r#"{"version":"0.4.0"}"#).is_some());
    }

    #[test]
    fn skew_warning_treats_a_bare_ok_body_as_a_pre_0_5_server() {
        let line = skew_warning("export", "http://h", "0.5.0", "ok")
            .expect("a bare \"ok\" body predates this warning mechanism");
        assert!(line.contains("pre-0.5 server"), "{line}");
        // trimmed the same way whether or not the body carries a newline
        assert_eq!(
            skew_warning("export", "http://h", "0.5.0", "ok\n"),
            Some(line)
        );
    }

    #[test]
    fn skew_warning_stays_silent_when_it_has_nothing_trustworthy_to_compare() {
        // JSON without a `version` field
        assert_eq!(
            skew_warning("compact", "http://h", "0.5.0", r#"{"status":"ok"}"#),
            None
        );
        // not JSON, and not the bare "ok" text either
        assert_eq!(
            skew_warning("compact", "http://h", "0.5.0", "garbage"),
            None
        );
        assert_eq!(skew_warning("compact", "http://h", "0.5.0", ""), None);
        // a version field that doesn't parse as (major, minor)
        assert_eq!(
            skew_warning("compact", "http://h", "0.5.0", r#"{"version":"unknown"}"#),
            None
        );
    }

    /// ADR 0044's record-format preflight, over its cases: a match, a
    /// mismatch, and absence — the last refuses for both verbs, since a
    /// server without the dimension neither reads nor writes this
    /// build's records.
    #[test]
    fn record_format_refusal_covers_match_mismatch_and_absence() {
        for verb in ["import", "export"] {
            let base = respond_once(
                "HTTP/1.1 200 OK",
                json!({"record_formats": [crate::format::FORMAT_VERSION]}),
            );
            assert_eq!(Api::new(base).record_format_refusal(verb), None);

            let base = respond_once("HTTP/1.1 200 OK", json!({"record_formats": ["2099-01-01"]}));
            let message = Api::new(base)
                .record_format_refusal(verb)
                .expect("a format this CLI cannot read must refuse");
            assert!(
                message.starts_with(&format!("taguru: {verb}: ")),
                "{message}"
            );
            assert!(message.contains(r#"reports ["2099-01-01"]"#), "{message}");
            assert!(message.contains("upgrade the older one"), "{message}");

            let base = respond_once("HTTP/1.1 200 OK", json!({"status": "ok"}));
            let message = Api::new(base)
                .record_format_refusal(verb)
                .expect("an absent record_formats refuses");
            assert!(
                message.contains("does not report a record_formats"),
                "{message}"
            );
        }
        let base = respond_once("HTTP/1.1 200 OK", json!({"status": "ok"}));
        assert!(
            Api::new(base)
                .record_format_refusal("export")
                .unwrap()
                .contains("nothing was fetched")
        );
        let base = respond_once("HTTP/1.1 200 OK", json!({"status": "ok"}));
        assert!(
            Api::new(base)
                .record_format_refusal("import")
                .unwrap()
                .contains("nothing was sent")
        );
    }

    /// A mixed-type `record_formats` array (a malformed capability
    /// announcement — a stray number among the dates) must refuse as a
    /// whole, not silently drop the bad element and match on whatever
    /// strings happened to parse: `["<this build's date>", 1]` naming
    /// this CLI's own version must still be treated as "no readable
    /// list" (absent), never as "the server carries this format."
    #[test]
    fn record_formats_refuses_whole_on_a_malformed_element_rather_than_dropping_it() {
        let base = respond_once(
            "HTTP/1.1 200 OK",
            json!({"record_formats": [crate::format::FORMAT_VERSION, 1]}),
        );
        assert_eq!(
            Api::new(base.clone()).record_formats(),
            RecordFormats::Absent
        );
        let base = respond_once(
            "HTTP/1.1 200 OK",
            json!({"record_formats": [crate::format::FORMAT_VERSION, 1]}),
        );
        let message = Api::new(base)
            .record_format_refusal("import")
            .expect("a malformed record_formats must refuse, not silently match");
        assert!(
            message.contains("does not report a record_formats"),
            "{message}"
        );
    }

    /// A `/version` that cannot be read — a 503, a body that is not
    /// JSON, a server that is not there — is not an absent
    /// `record_formats`: the preflight is skipped (no refusal), and the
    /// reason is kept for the warning rather than folded into "the
    /// server does not report".
    #[test]
    fn an_unreadable_version_is_unavailable_not_absent_and_does_not_refuse() {
        let base = respond_once(
            "HTTP/1.1 503 Service Unavailable",
            json!({"status": "error", "code": "unavailable"}),
        );
        match Api::new(base.clone()).record_formats() {
            RecordFormats::Unavailable(reason) => {
                assert!(reason.contains("503"), "{reason}");
            }
            other => panic!("a 503 is unavailable, got {other:?}"),
        }
        let base = respond_once(
            "HTTP/1.1 503 Service Unavailable",
            json!({"status": "error", "code": "unavailable"}),
        );
        assert_eq!(Api::new(base).record_format_refusal("import"), None);

        // Nothing listening: a connection failure.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        assert!(matches!(
            Api::new(base.clone()).record_formats(),
            RecordFormats::Unavailable(_)
        ));
        assert_eq!(Api::new(base).record_format_refusal("export"), None);

        // A 200 that is not JSON.
        let base = respond_once_raw("HTTP/1.1 200 OK", "not json");
        match Api::new(base).record_formats() {
            RecordFormats::Unavailable(reason) => {
                assert!(reason.contains("not JSON"), "{reason}");
            }
            other => panic!("a non-JSON body is unavailable, got {other:?}"),
        }
    }

    /// A minimal one-shot HTTP stub — bind, accept once, answer with a
    /// fixed status and JSON body, close. Enough to exercise
    /// `Api::get_raw`'s plumbing without a real taguru server.
    fn respond_once(status_line: &str, body: serde_json::Value) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let status_line = status_line.to_string();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut buffer = [0u8; 1024];
            let _ = stream.read(&mut buffer); // discard the request itself
            let body = body.to_string();
            let response = format!(
                "{status_line}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        });
        format!("http://{addr}")
    }

    /// [`respond_once`], with a raw (not necessarily JSON) body.
    fn respond_once_raw(status_line: &str, body: &str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let status_line = status_line.to_string();
        let body = body.to_string();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut buffer = [0u8; 1024];
            let _ = stream.read(&mut buffer);
            let response = format!(
                "{status_line}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        });
        format!("http://{addr}")
    }

    /// [`respond_once`], with extra header lines spliced into the
    /// response — the only way to exercise a `Retry-After` reading
    /// without a real taguru server in front of the client.
    /// `extra_headers` must already end each line with its own
    /// `\r\n`; the splice adds none of its own.
    fn respond_once_with_headers(
        status_line: &str,
        extra_headers: &str,
        body: serde_json::Value,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let status_line = status_line.to_string();
        let extra_headers = extra_headers.to_string();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut buffer = [0u8; 1024];
            let _ = stream.read(&mut buffer); // discard the request itself
            let body = body.to_string();
            let response = format!(
                "{status_line}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n{extra_headers}\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        });
        format!("http://{addr}")
    }

    /// A scripted multi-response HTTP stub — bind, accept one
    /// connection per entry in order, answer each with its own fixed
    /// status and JSON body, close, then move to the next. Lets a test
    /// exercise a client that issues several requests in sequence
    /// (`list_group_rows_paged`'s keyset walk) against one fake server, and
    /// hands back each request's start line so the test can assert on
    /// the query string the client actually sent.
    fn respond_in_order_capturing(
        responses: Vec<(&'static str, serde_json::Value)>,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let requests_clone = Arc::clone(&requests);
        std::thread::spawn(move || {
            for (status_line, body) in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                // One `read` may return part of the request line; keep
                // reading until the headers end so the recorded line is whole.
                let mut request = Vec::new();
                let mut buffer = [0u8; 2048];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    match stream.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(read) => request.extend_from_slice(&buffer[..read]),
                    }
                }
                let request = String::from_utf8_lossy(&request);
                let start_line = request.lines().next().unwrap_or("").to_string();
                requests_clone.lock().unwrap().push(start_line);
                let body = body.to_string();
                let response = format!(
                    "{status_line}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (format!("http://{addr}"), requests)
    }

    fn group_row(id: &str, name: &str) -> serde_json::Value {
        json!({"id": id, "name": name, "description": format!("about {name}")})
    }

    #[test]
    fn list_group_rows_walks_name_and_id_cursors_until_an_empty_page() {
        let (base, requests) = respond_in_order_capturing(vec![
            (
                "HTTP/1.1 200 OK",
                json!({"result": {"total": 4, "groups": [group_row("i1", "a"), group_row("i2", "b")]}}),
            ),
            (
                "HTTP/1.1 200 OK",
                json!({"result": {"total": 4, "groups": [group_row("i3", "b"), group_row("i4", "d")]}}),
            ),
            (
                "HTTP/1.1 200 OK",
                json!({"result": {"total": 4, "groups": []}}),
            ),
        ]);
        let api = Api::new(base);
        let rows = api
            .list_group_rows_paged(2)
            .expect("three pages should walk cleanly to an empty-page end");
        let row = |id: &str, name: &str| GroupRow {
            id: id.to_string(),
            name: name.to_string(),
            description: format!("about {name}"),
        };
        assert_eq!(
            rows,
            vec![
                row("i1", "a"),
                row("i2", "b"),
                row("i3", "b"),
                row("i4", "d")
            ]
        );

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3, "{requests:?}");
        assert!(
            requests[0].contains("limit=2") && !requests[0].contains("after="),
            "{}",
            requests[0]
        );
        // A name shared across the page break resumes inside its run.
        assert!(
            requests[1].contains("after=b") && requests[1].contains("after_id=i2"),
            "{}",
            requests[1]
        );
        assert!(
            requests[2].contains("after=d") && requests[2].contains("after_id=i4"),
            "{}",
            requests[2]
        );
    }

    /// The server may answer a page shorter than `limit` non-empty — a
    /// delete racing the seek — without that meaning the directory is
    /// exhausted. Only an empty page marks the end; a short-but-nonempty
    /// one must not truncate the walk.
    #[test]
    fn a_short_nonempty_page_does_not_end_the_walk() {
        let (base, requests) = respond_in_order_capturing(vec![
            (
                "HTTP/1.1 200 OK",
                json!({"result": {"total": 3, "groups": [group_row("i1", "a"), group_row("i2", "b")]}}),
            ),
            // Short (1 < limit 2) but non-empty: a delete raced the
            // seek on the server side. The walk must keep going.
            (
                "HTTP/1.1 200 OK",
                json!({"result": {"total": 3, "groups": [group_row("i3", "c")]}}),
            ),
            // Only this empty page is the real end.
            (
                "HTTP/1.1 200 OK",
                json!({"result": {"total": 3, "groups": []}}),
            ),
        ]);
        let api = Api::new(base);
        let rows = api
            .list_group_rows_paged(2)
            .expect("a short-but-nonempty page must not truncate enumeration");
        assert_eq!(rows.len(), 3);

        let requests = requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            3,
            "the short page at position 2 must not stop the walk: {requests:?}"
        );
        assert!(requests[2].contains("after=c"), "{}", requests[2]);
    }

    #[test]
    fn list_group_rows_refuses_a_page_that_does_not_advance() {
        for second in [
            // The same page again.
            json!([group_row("i1", "a"), group_row("i2", "b")]),
            // Same name as the cursor, an id at or below it.
            json!([group_row("i2", "b"), group_row("i9", "c")]),
            json!([group_row("i1", "b")]),
        ] {
            let (base, _requests) = respond_in_order_capturing(vec![
                (
                    "HTTP/1.1 200 OK",
                    json!({"result": {"total": 4, "groups": [group_row("i1", "a"), group_row("i2", "b")]}}),
                ),
                (
                    "HTTP/1.1 200 OK",
                    json!({"result": {"total": 4, "groups": second}}),
                ),
            ]);
            let api = Api::new(base);
            let error = api
                .list_group_rows_paged(2)
                .expect_err("a page that does not clear the cursor must not loop forever");
            assert!(error.contains("did not advance"), "{error}");
        }
    }

    /// A row without `id`, `name`, or `description` — including a
    /// pre-#995 server's row, whose `id` was the name and which had no
    /// `name` — is refused, never silently skipped.
    #[test]
    fn list_group_rows_refuses_a_row_missing_a_field() {
        for (row, missing) in [
            (json!({"name": "a", "description": ""}), "missing its id"),
            (
                json!({"id": "a", "description": "the old row"}),
                "missing its name",
            ),
            (json!({"id": "a", "name": "a"}), "missing its description"),
        ] {
            let base = respond_once(
                "HTTP/1.1 200 OK",
                json!({"result": {"total": 1, "groups": [row]}}),
            );
            let api = Api::new(base);
            let error = api
                .list_group_rows_paged(10)
                .expect_err("a listing entry without an id or a name must not be skipped");
            assert!(error.contains(missing), "{error}");
        }
    }

    #[test]
    fn an_empty_collection_lists_as_no_rows() {
        let base = respond_once(
            "HTTP/1.1 200 OK",
            json!({"result": {"total": 0, "groups": []}}),
        );
        let api = Api::new(base);
        assert_eq!(api.list_group_rows(), Ok(Vec::new()));
    }

    #[test]
    fn a_userinfo_url_is_rejected_and_a_bare_host_is_not() {
        assert!(reject_userinfo("https://user:tok@h").is_err());
        // password-only userinfo (`https://:tok@h`) is still userinfo
        assert!(reject_userinfo("https://:tok@h").is_err());
        assert!(reject_userinfo("https://h").is_ok());
        // left for `reject_unusable_base`'s "not a usable base URL"
        assert!(reject_userinfo("not a url").is_ok());
    }

    /// Issue #753: the safety-net cap, pinned literally — a drifted
    /// constant would silently change what "runaway response" means.
    #[test]
    fn the_remote_response_cap_is_pinned_literally() {
        assert_eq!(REMOTE_RESPONSE_CAP_BYTES, 268_435_456);
    }

    /// Issue #753: the entries walk mirrors `list_group_rows_paged`'s
    /// contract — a short-but-nonempty page continues (only an empty
    /// page ends the walk), and a page that does not advance past the
    /// cursor is refused rather than looping on duplicates.
    #[test]
    fn context_entry_listing_walks_pages_and_refuses_a_non_advancing_one() {
        fn row(name: &str) -> serde_json::Value {
            json!({
                "id": format!("id-{name}"), "name": name, "description": "", "pinned": false,
                "loaded": false, "dice_floor": null, "semantic_floor": null,
                "stats": {}, "usage": {}
            })
        }
        let (base, requests) = respond_in_order_capturing(vec![
            (
                "HTTP/1.1 200 OK",
                json!({"result": {"total": 3, "contexts": [row("a"), row("b")]}}),
            ),
            (
                "HTTP/1.1 200 OK",
                json!({"result": {"total": 3, "contexts": [row("c")]}}),
            ),
            (
                "HTTP/1.1 200 OK",
                json!({"result": {"total": 3, "contexts": []}}),
            ),
        ]);
        let api = Api::new(base);
        let names: Vec<String> = api
            .list_context_entries_paged(2)
            .expect("a short page continues the walk")
            .iter()
            .map(|entry| entry.name.clone())
            .collect();
        assert_eq!(names, ["a", "b", "c"]);
        // The short page did not end the walk on its own say-so: a
        // THIRD request went out, cursored past the short page's name.
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3, "{requests:?}");
        assert!(
            requests[2].contains("after=c") && requests[2].contains("after_id=id-c"),
            "{requests:?}"
        );

        let (base, _) = respond_in_order_capturing(vec![
            (
                "HTTP/1.1 200 OK",
                json!({"result": {"total": 2, "contexts": [row("a"), row("b")]}}),
            ),
            (
                "HTTP/1.1 200 OK",
                json!({"result": {"total": 2, "contexts": [row("b")]}}),
            ),
        ]);
        let api = Api::new(base);
        let error = api
            .list_context_entries_paged(2)
            .expect_err("a stuck cursor must refuse, never loop");
        assert!(error.contains("did not advance past 'b'"), "{error}");
    }

    #[test]
    fn pack_import_chunks_never_splits_a_batch_and_packs_under_the_cap() {
        let small = "a".repeat(100);
        let big = "b".repeat(IMPORT_CHUNK_BYTES);
        let chunks = pack_import_chunks(&[small.clone(), big.clone(), small.clone()]);
        assert_eq!(chunks.len(), 3, "a cap-sized batch travels alone, unsplit");
        assert_eq!(chunks[1], big);

        // One batch alone LARGER than the ceiling still travels whole:
        // its chunk exceeds the ceiling on purpose — the server's body
        // cap is the authority that refuses it, never a client split.
        let over = "c".repeat(IMPORT_CHUNK_BYTES + 1);
        let chunks = pack_import_chunks(&[small.clone(), over.clone(), small.clone()]);
        assert_eq!(chunks, vec![small.clone(), over, small.clone()]);

        let chunks = pack_import_chunks(&[small.clone(), small.clone()]);
        assert_eq!(chunks.len(), 1, "two small batches share one chunk");
        assert_eq!(chunks[0], format!("{small}\n{small}"));

        assert!(pack_import_chunks(&[]).is_empty());
    }

    /// The byte budget accounts for the joining newline exactly: two
    /// batches that fit with it share a chunk, one byte more splits
    /// them — and the cap itself is pinned literally, so a drifted
    /// constant fails here rather than in production against a
    /// server's 8 MiB refusal.
    #[test]
    fn pack_import_chunks_counts_the_separator_against_a_pinned_cap() {
        assert_eq!(IMPORT_CHUNK_BYTES, 2_097_152);
        let first = "x".repeat(IMPORT_CHUNK_BYTES / 2);
        let exactly = "y".repeat(IMPORT_CHUNK_BYTES - first.len() - 1);
        let chunks = pack_import_chunks(&[first.clone(), exactly]);
        assert_eq!(chunks.len(), 1, "len + 1 + len == cap still fits");
        assert_eq!(chunks[0].len(), IMPORT_CHUNK_BYTES);

        let over = "y".repeat(IMPORT_CHUNK_BYTES - first.len());
        let chunks = pack_import_chunks(&[first.clone(), over.clone()]);
        assert_eq!(chunks, vec![first, over], "one byte more splits");
    }

    #[test]
    fn an_unusable_base_is_rejected_with_the_fault_named() {
        assert_eq!(reject_unusable_base("http://h"), Ok(()));
        assert_eq!(reject_unusable_base("https://h:8248/prefix"), Ok(()));
        let error = reject_unusable_base("not a url").expect_err("unparseable");
        assert_eq!(error, "'not a url' is not a usable base URL");
        let error = reject_unusable_base("ftp://h").expect_err("wrong scheme");
        assert_eq!(
            error,
            "'ftp://h' uses 'ftp', but --url only supports http/https"
        );
    }

    #[test]
    fn version_skew_line_reads_one_health_request_over_http() {
        let base = respond_once(
            "HTTP/1.1 200 OK",
            json!({"status": "ok", "version": "0.1.0"}),
        );
        let api = Api::new(base.clone());
        let line = api
            .version_skew_line("import")
            .expect("0.1.0 differs from this build's own version");
        assert!(line.contains("0.1.0"), "{line}");
        assert!(line.contains(&base), "{line}");
    }

    #[test]
    fn only_a_missing_context_is_gone() {
        let ask = |status_line: &str, body: serde_json::Value| {
            Api::new(respond_once(status_line, body)).context_presence("some-id")
        };
        assert_eq!(
            ask("HTTP/1.1 404 Not Found", json!({"code": "no_context"})),
            Ok(ContextPresence::Gone)
        );
        assert_eq!(
            ask("HTTP/1.1 403 Forbidden", json!({"code": "forbidden"})),
            Ok(ContextPresence::HiddenByGrant)
        );
        assert_eq!(
            ask("HTTP/1.1 200 OK", json!({"result": {}})),
            Ok(ContextPresence::Exists)
        );
        assert!(ask("HTTP/1.1 404 Not Found", json!({"error": "no such page"})).is_err());
        assert!(
            ask(
                "HTTP/1.1 503 Service Unavailable",
                json!({"code": "overloaded"})
            )
            .is_err()
        );
    }

    #[test]
    fn only_a_missing_group_does_not_exist() {
        let ask = |status_line: &str, body: serde_json::Value| {
            Api::new(respond_once(status_line, body)).group_exists("some-id")
        };
        assert_eq!(
            ask("HTTP/1.1 404 Not Found", json!({"code": "no_group"})),
            Ok(false)
        );
        assert_eq!(ask("HTTP/1.1 200 OK", json!({"result": {}})), Ok(true));
        assert!(ask("HTTP/1.1 404 Not Found", json!({"error": "no such page"})).is_err());
        assert!(ask("HTTP/1.1 403 Forbidden", json!({"code": "forbidden"})).is_err());
    }

    #[test]
    fn a_shed_response_displays_its_retry_after_header() {
        let base = respond_once_with_headers(
            "HTTP/1.1 503 Service Unavailable",
            "retry-after: 1\r\n",
            json!({"status": "error", "code": "overloaded", "error": "server is at its heavy-operation ceiling"}),
        );
        let api = Api::new(base);
        let error = api
            .get_raw(&["contexts", "sake", "export"])
            .expect_err("503 must not be read as success");
        assert!(error.contains("503"), "{error}");
        assert!(error.contains("(Retry-After: 1)"), "{error}");
    }

    #[test]
    fn a_response_without_the_header_carries_no_retry_after_suffix() {
        let base = respond_once(
            "HTTP/1.1 404 Not Found",
            json!({"status": "error", "code": "no_context", "error": "no such context"}),
        );
        let api = Api::new(base);
        let error = api
            .get_raw(&["contexts", "nope", "export"])
            .expect_err("404 must not be read as success");
        assert!(!error.contains("Retry-After"), "{error}");
    }

    /// [`a_shed_response_displays_its_retry_after_header`], but through
    /// the POST envelope path (`Api::post` → `finish`) instead of
    /// `get_raw` — the one `compact --url`'s per-`context` and sweep
    /// calls actually walk, so this is the path this PR's own new
    /// behavior needs proven, not just the pre-existing GET path.
    #[test]
    fn a_shed_envelope_response_displays_its_retry_after_header() {
        let base = respond_once_with_headers(
            "HTTP/1.1 503 Service Unavailable",
            "retry-after: 7\r\n",
            json!({"status": "error", "code": "overloaded", "error": "heavy-operation ceiling"}),
        );
        let api = Api::new(base);
        let error = api
            .post(&["contexts", "sake", "compact"], &json!({}))
            .expect_err("503 must not be read as success");
        assert!(error.contains("503"), "{error}");
        assert!(error.contains("(Retry-After: 7)"), "{error}");
    }

    #[test]
    fn version_skew_line_is_none_on_a_non_200_health_response() {
        let base = respond_once(
            "HTTP/1.1 503 Service Unavailable",
            json!({"status": "error", "code": "unhealthy"}),
        );
        let api = Api::new(base);
        assert_eq!(api.version_skew_line("import"), None);
    }

    /// `import_chunk(stream, true)` appends `?dry_run=true` to the
    /// request line — `import --url --dry-run` (#247) depends on this
    /// to preview instead of applying.
    #[test]
    fn import_chunk_appends_dry_run_true_only_when_asked() {
        let (base, requests) = respond_in_order_capturing(vec![
            (
                "HTTP/1.1 200 OK",
                json!({"result": {"batches": []}, "status": "ok"}),
            ),
            (
                "HTTP/1.1 200 OK",
                json!({"result": {"batches": []}, "status": "ok"}),
            ),
        ]);
        let api = Api::new(base);
        api.import_chunk("{}\n", false).expect("a 200 must decode");
        api.import_chunk("{}\n", true).expect("a 200 must decode");
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2, "{requests:?}");
        assert!(!requests[0].contains("dry_run"), "{}", requests[0]);
        assert!(requests[1].contains("dry_run=true"), "{}", requests[1]);
    }

    /// A 413 decodes as [`ImportFailure::TooLarge`] — the one status
    /// `import --url` treats as safe to adapt to (halve and resend,
    /// ADR 0002 §9) rather than a refusal to stop on.
    #[test]
    fn import_chunk_classifies_a_413_as_too_large() {
        let base = respond_once(
            "HTTP/1.1 413 Payload Too Large",
            json!({"status": "error", "code": "payload_too_large", "error": "too big"}),
        );
        let api = Api::new(base);
        match api.import_chunk("{}\n", false) {
            Err(ImportFailure::TooLarge(message)) => {
                assert!(message.contains("too big"), "{message}")
            }
            _ => panic!("expected TooLarge, got a different outcome"),
        }
    }

    /// Any other non-200 decodes as [`ImportFailure::Refused`], with
    /// the parsed envelope riding along — `import --url`'s mid-stream
    /// refusal report reads `integrity`/`durable_batches` straight off
    /// this body rather than re-parsing the message text.
    #[test]
    fn import_chunk_carries_the_envelope_body_on_a_refusal() {
        let base = respond_once(
            "HTTP/1.1 404 Not Found",
            json!({
                "status": "error",
                "code": "no_context",
                "error": "no such context",
                "integrity": "durable_prefix",
                "durable_batches": 2,
            }),
        );
        let api = Api::new(base);
        match api.import_chunk("{}\n", false) {
            Err(ImportFailure::Refused {
                status,
                message,
                body,
            }) => {
                assert_eq!(status, 404);
                assert!(message.contains("no such context"), "{message}");
                assert_eq!(body["integrity"], "durable_prefix");
                assert_eq!(body["durable_batches"], 2);
            }
            _ => panic!("expected Refused, got a different outcome"),
        }
    }

    /// [`a_shed_response_displays_its_retry_after_header`]'s twin
    /// through `import_chunk`: a 503 still surfaces `Retry-After` in
    /// the displayed message, whichever [`ImportFailure`] variant that
    /// status maps to.
    #[test]
    fn import_chunk_displays_retry_after_on_a_shed_response() {
        let base = respond_once_with_headers(
            "HTTP/1.1 503 Service Unavailable",
            "retry-after: 3\r\n",
            json!({"status": "error", "code": "overloaded", "error": "heavy-operation ceiling"}),
        );
        let api = Api::new(base);
        let message = api
            .import_chunk("{}\n", false)
            .expect_err("503 must not be read as success")
            .into_message();
        assert!(message.contains("503"), "{message}");
        assert!(message.contains("(Retry-After: 3)"), "{message}");
    }

    struct RedirectingProxy {
        base: String,
        followed: Arc<AtomicUsize>,
    }

    fn read_whole_request(stream: &mut TcpStream) {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            match stream.read(&mut byte) {
                Ok(1) => head.extend_from_slice(&byte),
                _ => return,
            }
        }
        let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
        if head.contains("expect: 100-continue") {
            return;
        }
        let length: usize = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .and_then(|value| value.trim().parse().ok())
            .unwrap_or(0);
        let _ = stream.read_exact(&mut vec![0u8; length]);
    }

    fn answer_every_request(listener: TcpListener, response: String, served: Arc<AtomicUsize>) {
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                read_whole_request(&mut stream);
                served.fetch_add(1, Ordering::SeqCst);
                let _ = stream.write_all(response.as_bytes());
            }
        });
    }

    fn redirecting_proxy(status: u16) -> RedirectingProxy {
        let target = TcpListener::bind("127.0.0.1:0").unwrap();
        let location = format!("http://{}/followed", target.local_addr().unwrap());
        let followed = Arc::new(AtomicUsize::new(0));
        let envelope = r#"{"status":"ok","result":{}}"#;
        answer_every_request(
            target,
            format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{envelope}",
                envelope.len()
            ),
            Arc::clone(&followed),
        );
        let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", proxy.local_addr().unwrap());
        answer_every_request(
            proxy,
            format!(
                "HTTP/1.1 {status} Redirect\r\nlocation: {location}\r\ncontent-length: 5\r\nconnection: close\r\n\r\nlogin"
            ),
            Arc::new(AtomicUsize::new(0)),
        );
        RedirectingProxy { base, followed }
    }

    #[test]
    fn a_redirect_is_reported_as_the_answer_and_never_followed() {
        for status in [301, 302, 303, 307, 308] {
            let proxy = redirecting_proxy(status);
            let api = Api::new(proxy.base.clone());
            let answered = format!("answered {status}: login");

            let written = api
                .post_envelope(&["contexts", "sake", "compact"], &json!({}))
                .expect_err("a redirected write must fail")
                .into_message();
            assert!(written.contains(&answered), "{written}");
            let read = api
                .get(&["contexts"])
                .expect_err("a redirected read must fail");
            assert!(read.contains(&answered), "{read}");
            let raw = api
                .get_raw(&["contexts", "sake", "export"])
                .expect_err("a redirected raw read must fail");
            assert!(raw.contains(&answered), "{raw}");
            match api.import_chunk("{}\n", false) {
                Err(ImportFailure::Refused {
                    status: refused, ..
                }) => assert_eq!(refused, status),
                _ => panic!("a redirected import must be refused with {status}"),
            }
            let gone = api
                .context_presence("sake")
                .expect_err("a redirect confirms nothing");
            assert!(gone.contains(&answered), "{gone}");
            match api.record_formats() {
                RecordFormats::Unavailable(reason) => {
                    assert_eq!(reason, format!("GET /version answered {status}"));
                }
                other => panic!("a redirected /version is unavailable, got {other:?}"),
            }
            assert_eq!(api.version_skew_line("export"), None);

            assert_eq!(
                proxy.followed.load(Ordering::SeqCst),
                0,
                "no request may reach the redirect's target ({status})"
            );
        }
    }

    #[derive(Debug)]
    struct ScriptedTransport {
        buffers: LazyBuffers,
        sends: Vec<Result<(), ureq::Error>>,
        reads: Vec<Result<bool, ureq::Error>>,
        sends_attempted: usize,
        open: bool,
        tls: bool,
    }

    impl ScriptedTransport {
        fn new(
            sends: Vec<Result<(), ureq::Error>>,
            reads: Vec<Result<bool, ureq::Error>>,
        ) -> AnswerAfterFailedSend<Self> {
            AnswerAfterFailedSend::over(Self {
                buffers: LazyBuffers::new(64, 64),
                sends,
                reads,
                sends_attempted: 0,
                open: true,
                tls: false,
            })
        }
    }

    impl Transport for ScriptedTransport {
        fn buffers(&mut self) -> &mut dyn Buffers {
            &mut self.buffers
        }

        fn transmit_output(&mut self, _: usize, _: NextTimeout) -> Result<(), ureq::Error> {
            self.sends_attempted += 1;
            self.sends.remove(0)
        }

        fn await_input(&mut self, _: NextTimeout) -> Result<bool, ureq::Error> {
            self.reads.remove(0)
        }

        fn is_open(&mut self) -> bool {
            self.open
        }

        fn is_tls(&self) -> bool {
            self.tls
        }
    }

    fn io_failure(kind: std::io::ErrorKind) -> ureq::Error {
        ureq::Error::Io(std::io::Error::from(kind))
    }

    fn io_kind_of(outcome: Result<bool, ureq::Error>) -> std::io::ErrorKind {
        match outcome {
            Err(ureq::Error::Io(failure)) => failure.kind(),
            other => panic!("expected an I/O failure, got {other:?}"),
        }
    }

    fn any_timeout() -> NextTimeout {
        NextTimeout::default()
    }

    #[test]
    fn an_answer_that_arrived_is_read_after_the_send_failed() {
        let mut transport = ScriptedTransport::new(
            vec![Err(io_failure(std::io::ErrorKind::BrokenPipe))],
            vec![Ok(true), Ok(false)],
        );
        transport
            .transmit_output(1, any_timeout())
            .expect("the failed send is held back until the answer is looked for");
        transport
            .transmit_output(1, any_timeout())
            .expect("the rest of the request is dropped");
        assert_eq!(transport.transport.sends_attempted, 1);
        assert!(matches!(transport.await_input(any_timeout()), Ok(true)));
        assert!(
            matches!(transport.await_input(any_timeout()), Ok(false)),
            "the end of an answer that began is the end, not the send's failure"
        );
        assert!(
            !transport.is_open(),
            "a connection with a half-sent request is not reused"
        );
    }

    #[test]
    fn an_answer_already_buffered_when_the_send_fails_ends_where_the_connection_ends() {
        let mut transport = ScriptedTransport::new(
            vec![Err(io_failure(std::io::ErrorKind::BrokenPipe))],
            vec![Ok(false)],
        );
        transport.buffers().input_append_buf()[..4].copy_from_slice(b"HTTP");
        transport.buffers().input_appended(4);
        transport.transmit_output(1, any_timeout()).unwrap();
        assert!(matches!(transport.await_input(any_timeout()), Ok(false)));
        assert!(!transport.is_open());
    }

    #[test]
    fn a_send_that_failed_without_an_answer_reports_its_own_failure() {
        for unanswered in [
            Ok(false),
            Err(io_failure(std::io::ErrorKind::ConnectionReset)),
        ] {
            let mut transport = ScriptedTransport::new(
                vec![Err(io_failure(std::io::ErrorKind::BrokenPipe))],
                vec![unanswered],
            );
            transport.transmit_output(1, any_timeout()).unwrap();
            assert_eq!(
                io_kind_of(transport.await_input(any_timeout())),
                std::io::ErrorKind::BrokenPipe
            );
        }
    }

    #[test]
    fn a_read_that_times_out_after_a_failed_send_is_a_timeout() {
        let mut transport = ScriptedTransport::new(
            vec![Err(io_failure(std::io::ErrorKind::BrokenPipe))],
            vec![Err(ureq::Error::Timeout(ureq::Timeout::RecvResponse))],
        );
        transport.transmit_output(1, any_timeout()).unwrap();
        assert!(matches!(
            transport.await_input(any_timeout()),
            Err(ureq::Error::Timeout(ureq::Timeout::RecvResponse))
        ));
    }

    #[test]
    fn a_send_that_succeeds_changes_nothing() {
        let mut transport = ScriptedTransport::new(
            vec![Ok(()), Ok(())],
            vec![
                Ok(false),
                Err(io_failure(std::io::ErrorKind::ConnectionReset)),
            ],
        );
        transport.transmit_output(1, any_timeout()).unwrap();
        transport.transmit_output(1, any_timeout()).unwrap();
        assert_eq!(transport.transport.sends_attempted, 2);
        assert!(matches!(transport.await_input(any_timeout()), Ok(false)));
        assert_eq!(
            io_kind_of(transport.await_input(any_timeout())),
            std::io::ErrorKind::ConnectionReset
        );
        assert!(transport.is_open());
        transport.transport.open = false;
        assert!(!transport.is_open());
        assert!(!transport.is_tls());
        transport.transport.tls = true;
        assert!(transport.is_tls());
    }

    #[test]
    fn a_send_that_timed_out_is_a_timeout_and_is_not_held_back() {
        let mut transport = ScriptedTransport::new(
            vec![Err(ureq::Error::Timeout(ureq::Timeout::SendBody)), Ok(())],
            vec![],
        );
        assert!(matches!(
            transport.transmit_output(1, any_timeout()),
            Err(ureq::Error::Timeout(ureq::Timeout::SendBody))
        ));
        transport.transmit_output(1, any_timeout()).unwrap();
        assert_eq!(transport.transport.sends_attempted, 2);
    }

    const BODY_NO_SOCKET_BUFFER_HOLDS: usize = 24 * 1024 * 1024;
    const BODY_A_SOCKET_BUFFER_HOLDS: usize = 16 * 1024;

    fn read_request_head(stream: &mut TcpStream) {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if stream.read(&mut byte).unwrap_or(0) == 0 {
                return;
            }
            head.push(byte[0]);
        }
    }

    fn invites_the_body_then_closes_on_it(answer: Option<&'static str>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            read_request_head(&mut stream);
            let _ = stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
            let mut start_of_body = [0u8; 1024];
            let _ = stream.read_exact(&mut start_of_body);
            if let Some(body) = answer {
                let response = format!(
                    "HTTP/1.1 413 Payload Too Large\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        format!("http://{addr}")
    }

    #[test]
    fn a_413_followed_by_a_close_during_the_upload_is_read_as_too_large() {
        for size in [BODY_NO_SOCKET_BUFFER_HOLDS, BODY_A_SOCKET_BUFFER_HOLDS] {
            let base = invites_the_body_then_closes_on_it(Some(
                r#"{"status":"error","code":"payload_too_large","error":"too big"}"#,
            ));
            match Api::new(base).import_chunk(&"z".repeat(size), false) {
                Err(ImportFailure::TooLarge(message)) => {
                    assert!(message.contains("too big"), "{message}")
                }
                other => panic!("expected TooLarge for {size} byte(s), got {other:?}"),
            }
        }
    }

    fn answers_with_a_body_cut_short(status_line: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            read_request_head(&mut stream);
            let _ = stream.write_all(
                format!("{status_line}\r\ncontent-length: 500\r\n\r\n{{\"status\"").as_bytes(),
            );
        });
        format!("http://{addr}")
    }

    #[test]
    fn a_413_whose_body_is_cut_short_is_still_too_large() {
        let base = answers_with_a_body_cut_short("HTTP/1.1 413 Payload Too Large");
        match Api::new(base).import_chunk("{}\n", false) {
            Err(ImportFailure::TooLarge(message)) => {
                assert!(
                    message.contains("answered 413: the answer's body was unreadable"),
                    "{message}"
                )
            }
            other => panic!("expected TooLarge, got {other:?}"),
        }
    }

    #[test]
    fn any_other_answer_whose_body_is_cut_short_is_a_transport_failure() {
        for status_line in ["HTTP/1.1 200 OK", "HTTP/1.1 400 Bad Request"] {
            let base = answers_with_a_body_cut_short(status_line);
            match Api::new(base).import_chunk("{}\n", false) {
                Err(ImportFailure::Transport(message)) => {
                    assert!(message.contains("unreadable response"), "{message}")
                }
                other => panic!("expected Transport for {status_line}, got {other:?}"),
            }
        }
    }

    #[test]
    fn a_close_during_the_upload_without_an_answer_is_a_transport_failure() {
        for size in [BODY_NO_SOCKET_BUFFER_HOLDS, BODY_A_SOCKET_BUFFER_HOLDS] {
            let base = invites_the_body_then_closes_on_it(None);
            match Api::new(base).import_chunk(&"z".repeat(size), false) {
                Err(ImportFailure::Transport(message)) => {
                    assert!(message.contains("/import: "), "{message}")
                }
                other => panic!("expected Transport for {size} byte(s), got {other:?}"),
            }
        }
    }
}
