//! LK19 (KU §2.2): "within the public API, `KeyRing` is the only source of
//! AACS-decrypted data". Each door below must not compile.
//! Per spec; do not change without a spec citation proving otherwise.
//!
//! `DecryptKeys::Aacs` construction (§2.2: "`#[non_exhaustive]` on the variant"):
//! ```compile_fail
//! let _ = freemkv_engine::decrypt::DecryptKeys::Aacs {
//!     unit_keys: Vec::new(),
//!     format: freemkv_engine::disc::ContentFormat::BdTs,
//! };
//! ```
//! `AacsKeyMap::from_ranges` (§2.2: "`pub(crate)`"):
//! ```compile_fail
//! let _ = freemkv_engine::decrypt::AacsKeyMap::from_ranges(vec![(0, 3, 0)]);
//! ```
//! `AacsKeyMap::from_ranges_phased` (§2.2: "`pub(crate)`"):
//! ```compile_fail
//! use freemkv_engine::decrypt::{AacsKeyMap, Phase};
//! let _ = AacsKeyMap::from_ranges_phased(vec![(0, 3, 0, Phase::All)]);
//! ```
//! `sector::Keying::ring`, which installs a key map (crate-private):
//! ```compile_fail,E0624
//! let _ = freemkv_engine::sector::Keying::ring;
//! ```
//! `KeyRing::key_map` and `KeyRing::decrypt_keys`, the map and keys it takes (crate-private):
//! ```compile_fail,E0624
//! fn f(r: &freemkv_engine::keys::KeyRing) {
//!     let _ = r.key_map();
//! }
//! ```
//! ```compile_fail,E0624
//! fn f(r: &freemkv_engine::keys::KeyRing) {
//!     let _ = r.decrypt_keys();
//! }
//! ```
//! `aacs::content::decrypt_unit` (§2.2: "`pub(crate)`"):
//! ```compile_fail
//! freemkv_engine::aacs::content::decrypt_unit(&mut [0u8; 6144], &[0u8; 16]);
//! ```
//!
//! `aacs::content::unit_key_opens` is a `keyproof`-gated key→content oracle, so
//! the DEFAULT public API carries no "did this key open this unit" answer. The
//! door below is itself gated to `not(keyproof)` so it asserts absence only in a
//! build where the oracle is meant to be absent (and does not false-fail under
//! `--features keyproof`, where the symbol is intentionally present).

/// With `keyproof` OFF, `aacs::content::unit_key_opens` must not exist:
/// ```compile_fail,E0425
/// freemkv_engine::aacs::content::unit_key_opens(
///     &[0u8; 6144], &[0u8; 16], freemkv_engine::disc::ContentFormat::BdTs);
/// ```
#[cfg(not(feature = "keyproof"))]
pub(crate) mod keyproof_gated_off {}
