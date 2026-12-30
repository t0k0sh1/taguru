//! `RouteMap`: parses and queries the `context`→shard map that
//! `TAGURU_ROUTE_MAP` names.

use super::*;

/// The `context`→shard map, parsed from `TAGURU_ROUTE_MAP` (ADR 0058).
/// Shards are deduped by URL in file order. A line keyed by a context
/// id (`ids`) says which shard holds an existing context; one keyed by
/// a display name (`names`) says where a context created under that
/// name lands; `fallback` is the `*` entry, for creates no name line
/// routes.
#[derive(Debug)]
pub(crate) struct RouteMap {
    pub(super) shards: Vec<String>,
    pub(super) ids: BTreeMap<String, usize>,
    pub(super) names: BTreeMap<String, usize>,
    pub(super) fallback: Option<usize>,
    /// Which shard answered for a context id, learned from ownership
    /// probes and seeded with the map's id lines. It lives inside the
    /// snapshot on purpose: a hot reload builds a new `RouteMap`, so
    /// the cache restarts from the new map's id lines, and an index
    /// stored here always indexes THIS map's shard list.
    pub(super) owners: OwnerCache,
    pub(super) probe_silence: ProbeSilence,
}

#[derive(Debug, Default)]
pub(super) struct ProbeSilence {
    until: Mutex<BTreeMap<usize, Instant>>,
}

impl ProbeSilence {
    pub(super) fn holds(&self, shard: usize) -> bool {
        self.until
            .lock()
            .get(&shard)
            .is_some_and(|until| Instant::now() < *until)
    }

    pub(super) fn keep_for(&self, shard: usize, waited: Duration) {
        if let Some(until) = Instant::now().checked_add(waited) {
            let mut silent = self.until.lock();
            let kept = silent.entry(shard).or_insert(until);
            *kept = until.max(*kept);
        }
    }
}

#[derive(Debug)]
pub(super) struct RequestMap {
    map: Arc<RouteMap>,
    given_up: Mutex<BTreeSet<usize>>,
}

impl RequestMap {
    pub(super) fn new(map: Arc<RouteMap>) -> Self {
        Self {
            map,
            given_up: Mutex::default(),
        }
    }

    pub(super) fn gives_up_on(&self, shard: usize) -> bool {
        self.given_up.lock().contains(&shard) || self.map.probe_silence.holds(shard)
    }

    pub(super) fn skips_probe_of(&self, shard: usize) -> bool {
        let silent = self.map.probe_silence.holds(shard);
        if silent {
            self.given_up.lock().insert(shard);
        }
        silent
    }

    pub(super) fn probe_answered(&self, shard: usize) {
        self.given_up.lock().remove(&shard);
    }

    pub(super) fn probe_timed_out(&self, shard: usize, waited: Duration) {
        self.map.probe_silence.keep_for(shard, waited);
        self.given_up.lock().insert(shard);
    }
}

impl std::ops::Deref for RequestMap {
    type Target = RouteMap;

    fn deref(&self) -> &RouteMap {
        &self.map
    }
}

/// How many id→shard verdicts one map snapshot remembers. About 100
/// bytes an entry, so the cap holds the router near 6 MiB however
/// many distinct ids its callers name.
pub(super) const OWNER_CACHE_CAPACITY: usize = 65_536;

/// The router-side id→shard cache behind [`super::locate_owner`]
/// (#130's probes made every proxied call cost the caller rate-limit
/// budget on every shard). A hit skips the probe, so a proxied call
/// costs the owning shard one request, as a single instance would.
/// Entries are forgotten when the owner answers a 404 or 409 for the
/// id, when a router `DELETE` drops the context, and whenever the map
/// reloads. An id line is only the entry the cache starts with: it is
/// forgotten the same way, so a line naming the wrong shard costs one
/// 404 and then the probes (ADR 0058 §2.2). Bounded: once full, an
/// arbitrary entry is evicted for each new id.
#[derive(Debug, Default)]
pub(super) struct OwnerCache {
    entries: Mutex<std::collections::HashMap<String, usize>>,
}

impl OwnerCache {
    pub(super) fn get(&self, id: &str) -> Option<usize> {
        self.entries.lock().get(id).copied()
    }

    pub(super) fn remember(&self, id: &str, shard: usize) {
        let mut entries = self.entries.lock();
        if entries.len() >= OWNER_CACHE_CAPACITY
            && !entries.contains_key(id)
            && let Some(evicted) = entries.keys().next().cloned()
        {
            entries.remove(&evicted);
        }
        entries.insert(id.to_string(), shard);
    }

    pub(super) fn forget(&self, id: &str) {
        self.entries.lock().remove(id);
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.entries.lock().len()
    }
}

impl RouteMap {
    /// One `key = url` per line, `#` comments and blank lines ignored —
    /// the same boring dialect as the config file. The key is a context
    /// id when it is a canonical UUID, `*` for the fallback, and a
    /// display name otherwise; a key that reads as a UUID in any other
    /// spelling is refused rather than taken for a name (ADR 0058 §2.1).
    /// Refused whole on the first malformed line: a route map with a
    /// silent hole misroutes forever.
    pub(crate) fn parse(text: &str) -> Result<Self, String> {
        let mut shards: Vec<String> = Vec::new();
        let mut ids = BTreeMap::new();
        let mut names = BTreeMap::new();
        let mut fallback = None;
        let shard_index = |url: &str, shards: &mut Vec<String>| -> usize {
            let url = url.trim_end_matches('/').to_string();
            match shards.iter().position(|known| *known == url) {
                Some(index) => index,
                None => {
                    shards.push(url);
                    shards.len() - 1
                }
            }
        };
        let text = crate::config::strip_leading_bom(text);
        for (number, line) in text.lines().enumerate() {
            let number = number + 1;
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, url)) = line.split_once('=') else {
                return Err(format!(
                    "line {number}: expected 'context-id = shard-url', 'name = shard-url', \
                     or '* = shard-url'"
                ));
            };
            let (key, url) = (key.trim(), url.trim());
            if key.is_empty() {
                return Err(format!("line {number}: the context id or name is empty"));
            }
            if !url.starts_with("http://") && !url.starts_with("https://") {
                return Err(format!(
                    "line {number}: '{url}' is not an http(s) shard URL"
                ));
            }
            // Shard URLs surface verbatim in logs, error messages, and
            // /metrics labels, so a URL carrying userinfo would leak
            // its credentials there — refused at the door instead.
            // The message deliberately does NOT echo the URL: the boot
            // and reload paths print this error.
            let authority = &url[url.find("//").expect("scheme checked above") + 2..];
            let head = authority.split(['/', '?', '#']).next().unwrap_or_default();
            if head.contains('@') {
                return Err(format!(
                    "line {number}: the shard URL carries userinfo ('user@host') — shard \
                     URLs appear in logs and metrics labels, so credentials are refused"
                ));
            }
            // The HOST alone: an IPv6 literal keeps its brackets,
            // anything else ends at the port colon — so a bare scheme
            // ('http://', 'http:///path') AND a port-only authority
            // ('http://:8248') both refuse here, with the line number,
            // instead of storing a shard no dial can ever reach. The
            // message deliberately does not echo the URL: a hostless
            // spelling can still carry a secret in its query, and this
            // error prints at boot and reload (the same posture as the
            // userinfo refusal above).
            let host = match head.strip_prefix('[') {
                Some(rest) => rest.split(']').next().unwrap_or_default(),
                None => head.split(':').next().unwrap_or_default(),
            };
            if host.is_empty() {
                return Err(format!("line {number}: the shard URL names no host"));
            }
            if key == "*" {
                if fallback.is_some() {
                    return Err(format!("line {number}: '*' fallback given twice"));
                }
                fallback = Some(shard_index(url, &mut shards));
            } else if crate::registry::is_context_id(key) {
                if ids
                    .insert(key.to_string(), shard_index(url, &mut shards))
                    .is_some()
                {
                    return Err(format!("line {number}: context id '{key}' is mapped twice"));
                }
            } else if let Ok(id) = uuid::Uuid::try_parse(key) {
                // Taken for a name, it would never match the id it
                // spells — the silent hole this parse exists to refuse.
                return Err(format!(
                    "line {number}: '{key}' reads as a context id but is not spelled as one \
                     — write the id as '{id}' (a display name cannot be routed in a UUID's \
                     shape)"
                ));
            } else if names
                .insert(key.to_string(), shard_index(url, &mut shards))
                .is_some()
            {
                return Err(format!(
                    "line {number}: context name '{key}' is mapped twice"
                ));
            }
        }
        if shards.is_empty() {
            return Err("the route map names no shards".to_string());
        }
        let owners = OwnerCache::default();
        for (id, shard) in &ids {
            owners.remember(id, *shard);
        }
        Ok(Self {
            shards,
            ids,
            names,
            fallback,
            owners,
            probe_silence: ProbeSilence::default(),
        })
    }

    /// Where a context created under `name` lands: its name line, else
    /// the `*` fallback.
    pub(super) fn shard_of(&self, name: &str) -> Option<usize> {
        self.names.get(name).copied().or(self.fallback)
    }

    /// The shard the map's id line names for `id`, if it has one.
    pub(super) fn pinned(&self, id: &str) -> Option<usize> {
        self.ids.get(id).copied()
    }

    /// Which copy of a context two shards both list is the map's: the
    /// shard its id line names, else the one its name would be created
    /// on.
    pub(super) fn listing_owner(&self, id: &str, name: &str) -> Option<usize> {
        self.pinned(id).or_else(|| self.shard_of(name))
    }

    pub(super) fn all(&self) -> impl Iterator<Item = usize> {
        0..self.shards.len()
    }

    pub(super) fn url(&self, shard: usize) -> &str {
        &self.shards[shard]
    }
}
