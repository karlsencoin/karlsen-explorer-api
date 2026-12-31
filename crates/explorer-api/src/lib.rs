//! Karlsen explorer API: a wire-compatible, read-only replacement for the
//! legacy Python `rest-v2` service.

pub mod address;
pub mod config;
pub mod day_rewards;
pub mod count_cache;
pub mod difficulty;
pub mod emission;
pub mod error;
pub mod live;
pub mod market;
pub mod miner;
pub mod node;
pub mod pool_payouts;
pub mod pyfloat;
pub mod response_cache;
pub mod routes;
pub mod state;
pub mod transactions;
pub mod utxo_cache;

pub use state::AppState;
