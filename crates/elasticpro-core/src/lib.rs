//! ElasticPro desktop core.
//!
//! Everything the browser extension delegated to its service worker lives here, plus
//! what a browser could never do: open its own SSH connection to a jump host, decide
//! for itself which certificates to trust, and keep a credential in the OS vault.
//!
//! The UI talks to this crate through one JSON message API (`bridge::Core::handle`),
//! identical in shape to the extension's `chrome.runtime.sendMessage` protocol, so the
//! pages did not have to change.

pub mod activity;
pub mod auth;
pub mod backup;
pub mod bridge;
pub mod cluster_meta;
pub mod cluster_save;
pub mod cluster_secrets;
pub mod collection;
pub mod compliance;
pub mod key_rotation;
pub mod config_diff;
pub mod crypto;
pub mod data_routing;
pub mod delay_sink;
pub mod errors;
pub mod fleet;
pub mod gate;
pub mod guard;
pub mod hcvault;
pub mod health;
pub mod health_history;
pub mod history_store;
pub mod housekeeping;
pub mod http;
pub mod inflight;
pub mod jobs;
pub mod logdelay;
pub mod logmap_notes;
pub mod memory;
pub mod notify;
pub mod plan_templates;
pub mod play;
pub mod repo_size;
pub mod report;
pub mod request_cost;
pub mod silences;
pub mod saved_queries;
pub mod settings;
pub mod socks;
pub mod ssh;
pub mod tasks;
pub mod tls;
pub mod user_prefs;
pub mod vault_files;
pub mod volume;
pub mod worker;
pub mod zabbix_api;
pub mod zbx_link;
pub mod zbx_conflicts;
pub mod zbx_overlay;
pub mod zbx_push;
pub mod zbx_sso;
#[cfg(feature = "vault")]
pub mod vault;

pub use bridge::Core;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
