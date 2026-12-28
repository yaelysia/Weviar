//! Portable member identity and authenticated native capabilities.
//! Platform permissions and OS account selection stay in their owning adapter.
pub mod clock;
pub mod identity;
pub mod ledger;
pub mod membership;
pub mod tunnel;
#[cfg(feature = "rpc")]
pub mod tls;
#[cfg(feature = "rpc")]
pub mod rpc;
#[cfg(feature = "rpc")]
pub mod storage;
#[cfg(feature = "rpc")]
pub mod content;
#[cfg(feature = "rpc")]
pub mod android_control;
#[cfg(feature = "rpc")]
pub mod assistant;
#[cfg(feature = "rpc")]
mod private_state;
#[cfg(feature = "rpc")]
mod request_receipt;
#[cfg(feature = "network")]
pub mod network;
#[cfg(feature = "network")]
pub mod iroh_transport;
#[cfg(feature = "ffi")]
pub mod ffi;
#[cfg(all(feature = "ffi", target_os = "android"))]
mod android;

#[cfg(feature = "ffi")]
uniffi::setup_scaffolding!();
