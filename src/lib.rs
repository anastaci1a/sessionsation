#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "tests are exempt from owned roles"
    )
)]
/// `Display` (`$f` writes `$s`) and `Error` for an error type: the one shape of every error type.
macro_rules! error_type {
    ($t:ty, |$s:pat, $f:ident| $body:expr) => {
        impl std::fmt::Display for $t {
            fn fmt(&self, $f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                let $s = self;
                $body
            }
        }
        impl std::error::Error for $t {}
    };
}
pub(crate) use error_type;
pub mod accounts;
pub mod agent;
pub mod api;
pub mod automatic;
pub mod autostart;
mod background;
pub mod caller_origin;
pub mod catalog;
pub mod cli_views;
pub mod compatibility;
pub mod config;
pub mod control;
pub mod daemon;
pub mod disk_space;
pub mod external;
pub(crate) mod file_cache;
pub(crate) mod generation;
pub mod identity;
mod lifecycle;
pub mod live_activity;
pub mod messaging;
pub mod model;
pub mod native_activity;
pub mod paths;
pub mod plan;
pub(crate) mod proc;
pub mod provider;
pub mod questions;
pub(crate) mod record;
pub mod rpc;
pub mod scheduler;
mod self_executable;
pub mod session_launch;
pub mod session_model;
pub mod shared_state;
pub mod simulation;
pub mod store;
pub mod sync;
pub mod timing;
pub mod turn_notify;
pub mod usage_history;

mod terminal;

pub mod pane_reuse;

pub mod launch;
pub mod layout;
pub mod login;
pub mod logout;
pub mod resume;
pub mod retention;

pub mod account_deletion;
pub mod account_rename;
pub mod alias;
pub mod auto_recover;
pub mod claude_idle;
pub mod claude_switch;
pub mod inline;
pub mod reset_credit;
pub mod root_migrate;

#[cfg(test)]
mod guard;
