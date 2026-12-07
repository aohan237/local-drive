pub mod accounts;
pub mod auth;
pub mod client;
pub mod error;

pub const DEFAULT_SERVER_URL: &str = "http://10.64.144.233:5000";

pub use accounts::{AccountProfile, AccountStore, AppConfig, BackendKind};
pub use client::{DufsClient, RemoteEntry};
pub use error::DufsError;
