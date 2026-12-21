//! Security: the persisted auth state of a restricted mesh board ([`auth_store`]), secrets at
//! rest sealed with the device master key ([`secrets`]), and secure pairing — ticket + peer
//! authentication over iroh ([`secure`]).

pub mod auth_store;
#[cfg(feature = "mesh")]
pub mod invite;
pub mod secrets;
pub mod secure;
#[cfg(any(feature = "mesh", feature = "manifest"))]
pub mod user_config;
