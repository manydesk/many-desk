// The release key: signs a release's SHA256SUMS, so that an update is ManyDesk's even if the
// GitHub account or its CI is not ours any more. The secret half stays off GitHub, with the
// maintainer (scripts/sign-release.sh, examples/release-sign.rs); the app has the public half
// (platform/update.rs RELEASE_KEY). BIP-340 Schnorr, as for the identity keys (ident.rs).
use k256::schnorr::{Signature, VerifyingKey};
use sha2::{Digest, Sha256};

/// What is signed: the SHA-256 of a label and the file.
pub fn digest(sums: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"manydesk-release-v1\0");
    h.update(sums);
    h.finalize().into()
}

/// Whether `sig` (hex) is `key`'s (hex) signature of this SHA256SUMS.
pub fn verify(key: &str, sums: &[u8], sig: &str) -> bool {
    let Some(pk) = hex::decode(key).ok().and_then(|b| VerifyingKey::from_slice(&b).ok()) else { return false };
    // (k256 panics on a slice that is not 64 bytes)
    let Some(sig) = hex::decode(sig.trim()).ok().filter(|b| b.len() == 64).and_then(|b| Signature::try_from(b.as_slice()).ok()) else { return false };
    pk.verify_raw(&digest(sums), &sig).is_ok()
}
