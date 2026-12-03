//! The records a Neptune swap lock carries on chain, so that a wallet restored from its seed
//! alone can still finish every swap it was in.
//!
//! - The giver's own record (the coin's opening, its refund key and the secret) is sealed to
//!   the giver itself: ChaCha20-Poly1305 under a key from the giver's seed, with a fresh
//!   random nonce for every record.
//! - The note is sealed to the receiver's note key (an X25519 key from the receiver's seed,
//!   named in its quote or accept): an ephemeral key per record, HKDF-SHA256, ChaCha20-
//!   Poly1305. Nothing in a sealed record names whom it is for; a wallet tries each one.
//!
//! Not post-quantum: a hybrid is the next step, as for sealed messages.

use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use hkdf::Hkdf;
use rand_core::{OsRng, RngCore};
use sha2::Sha256;
use x25519_dalek::{EphemeralSecret, PublicKey, StaticSecret};

const OWN_INFO: &[u8] = b"neptune-swap/lock-record/own/v1";
const NOTE_INFO: &[u8] = b"neptune-swap/lock-record/note/v1";

fn own_cipher(key: &[u8; 32]) -> ChaCha20Poly1305 {
    let mut k = [0u8; 32];
    Hkdf::<Sha256>::new(None, key).expand(OWN_INFO, &mut k).expect("32 bytes is a valid HKDF length");
    ChaCha20Poly1305::new(&k.into())
}

/// Seals `plaintext` to the holder of `key` (a secret from the sealer's own seed).
pub fn seal_own(key: &[u8; 32], plaintext: &[u8]) -> Vec<u8> {
    let mut nonce = [0u8; 12];
    OsRng.fill_bytes(&mut nonce);
    let sealed = own_cipher(key).encrypt(Nonce::from_slice(&nonce), plaintext).expect("encryption of a bounded record");
    [nonce.as_slice(), &sealed].concat()
}

/// Opens a record sealed with [`seal_own`] under `key`; None when it is not one.
pub fn open_own(key: &[u8; 32], sealed: &[u8]) -> Option<Vec<u8>> {
    let (nonce, ct) = sealed.split_at_checked(12)?;
    own_cipher(key).decrypt(Nonce::from_slice(nonce), ct).ok()
}

/// The public note key of the note-key secret `secret`, as named in a quote or an accept.
pub fn note_public(secret: &[u8; 32]) -> [u8; 32] {
    PublicKey::from(&StaticSecret::from(*secret)).to_bytes()
}

fn note_cipher(shared: &[u8; 32], epk: &[u8; 32], rpk: &[u8; 32]) -> ChaCha20Poly1305 {
    let salt = [epk.as_slice(), rpk.as_slice()].concat();
    let mut k = [0u8; 32];
    Hkdf::<Sha256>::new(Some(&salt), shared).expand(NOTE_INFO, &mut k).expect("32 bytes is a valid HKDF length");
    ChaCha20Poly1305::new(&k.into())
}

/// Seals `plaintext` to the note key `public`. None for a key no one can hold the secret of
/// (a low-order point: the shared secret would be known to all).
pub fn seal_to(public: &[u8; 32], plaintext: &[u8]) -> Option<Vec<u8>> {
    let ephemeral = EphemeralSecret::random_from_rng(OsRng);
    let epk = PublicKey::from(&ephemeral).to_bytes();
    let shared = ephemeral.diffie_hellman(&PublicKey::from(*public));
    if !shared.was_contributory() {
        return None;
    }
    // A fresh ephemeral key gives every record a key of its own: the nonce can be fixed.
    let ct = note_cipher(shared.as_bytes(), &epk, public).encrypt(Nonce::from_slice(&[0; 12]), plaintext).ok()?;
    Some([epk.as_slice(), &ct].concat())
}

/// Opens a record sealed with [`seal_to`] to the public key of `secret`; None when it is not
/// for this key.
pub fn open_sealed(secret: &[u8; 32], sealed: &[u8]) -> Option<Vec<u8>> {
    let (epk, ct) = sealed.split_at_checked(32)?;
    let epk: [u8; 32] = epk.try_into().ok()?;
    let me = StaticSecret::from(*secret);
    let shared = me.diffie_hellman(&PublicKey::from(epk));
    if !shared.was_contributory() {
        return None;
    }
    let rpk = PublicKey::from(&me).to_bytes();
    note_cipher(shared.as_bytes(), &epk, &rpk).decrypt(Nonce::from_slice(&[0; 12]), ct).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_opens_only_for_its_holder_and_says_nothing_about_it() {
        let own = [3u8; 32];
        let a = seal_own(&own, b"record");
        let b = seal_own(&own, b"record");
        assert_ne!(a, b, "a fresh nonce for every record");
        assert_eq!(open_own(&own, &a).as_deref(), Some(&b"record"[..]));
        assert_eq!(open_own(&[4; 32], &a), None);
        assert_eq!(open_own(&own, &a[..8]), None);

        let secret = [5u8; 32];
        let public = note_public(&secret);
        let sealed = seal_to(&public, b"note").unwrap();
        assert!(!sealed.windows(32).any(|w| w == public), "the record does not name its key");
        assert_eq!(open_sealed(&secret, &sealed).as_deref(), Some(&b"note"[..]));
        assert_eq!(open_sealed(&[6; 32], &sealed), None, "another key");
        assert_eq!(open_own(&secret, &sealed), None, "a note record is not an own record");
        assert_eq!(seal_to(&[0; 32], b"note"), None, "a key whose secret everyone knows");
    }
}
