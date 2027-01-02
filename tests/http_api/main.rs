//! HTTP integration tests: the real binary, spawned on a free port with
//! a scratch data directory, driven through the same retrieval loop the
//! protocol documents. Everything here was once verified by hand with
//! curl; this pins it so handler wiring and response shapes cannot
//! regress silently.
//!
//! Split by concern across this directory's modules; `support` is the
//! shared server harness, everything else is one test cluster.

mod support;

mod annotations;
mod associations;
mod auth;
mod benchmark;
mod benchmark_search;
mod calibrate;
mod changes;
mod communities;
mod consolidation;
mod contract;
mod coverage;
mod directory;
mod directory_labels_compact;
mod embed_breaker;
mod errors;
mod evaluate;
mod evaluate_assembly;
mod evaluate_fixture;
mod evidence;
mod explore_audit;
mod extract;
mod groups;
mod groups_cross_mcp;
mod hermetic_env;
mod key_grants_cross_context;
mod mcp_basics;
mod metrics;
#[cfg(unix)]
mod non_utf8_env;
mod observability;
mod offline_import;
mod passages;
mod promote;
mod quotas;
mod recall;
mod reload;
mod remote_compact;
mod remote_export;
mod remote_import;
mod replication;
mod resolve;
mod resolve_match;
mod retract_erasure;
mod retrieval_cache;
mod retrieval_core;
mod routing;
mod schema;
mod schema_audit;
mod schema_export_import;
mod schema_import;
mod schema_retrieval;
mod schema_type_label;
mod search_log;
mod search_plan;
mod semantic_cache;
mod server;
mod server_ops;
mod source_metadata;
#[cfg(unix)]
mod startup_log;
mod temporal_window;
mod tracing_pipeline;
mod tracing_router;
mod unshipped_writes;
mod vocabulary;
mod width_probe;
