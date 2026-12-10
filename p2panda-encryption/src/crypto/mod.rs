// SPDX-License-Identifier: MIT OR Apache-2.0

//! Core cryptographic algorithms and random number generator.
//!
//! "Basic" Algorithms:
//! - DHKEM-X25519 HPKE
//! - SHA256 HKDF
//! - ChaCha20Poly1305 AEAD
//! - Ed25519 (SHA512) DSA
//!
//! "Extended" Algorithms:
//! - XEdDSA (DSA with X25519)
//! - XChaCha20Poly1305 (large IVs)
pub mod aead;
pub mod hkdf;
pub mod hpke;
mod secret;
pub mod sha2;
pub mod x25519;
pub mod xchacha20;
pub mod xeddsa;

pub use secret::Secret;
