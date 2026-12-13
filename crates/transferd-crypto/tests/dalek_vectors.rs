//! Pinned Ed25519 and X25519 outputs. An upgrade of ed25519-dalek or x25519-dalek is checked against
//! values that come from neither crate:
//!
//! - RFC 8032 section 7.1, test 1 (Ed25519, empty message);
//! - RFC 7748 section 6.1 (X25519, Alice and Bob);
//! - `vectors/crypto.json`, the identity section, which the Python and TypeScript implementations
//!   check too.
//!
//! The RFC values were checked against an independent implementation (the Python `cryptography`
//! package) when they were written here.

use transferd_crypto::identity::HybridSigningKey;
use x25519_dalek::{PublicKey, StaticSecret};

fn fixed<const N: usize>(hex_text: &str) -> [u8; N] {
    hex::decode(hex_text)
        .expect("valid hex")
        .try_into()
        .expect("expected length")
}

fn shared_vectors() -> serde_json::Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../vectors/crypto.json");
    let text = std::fs::read_to_string(path).expect("vectors/crypto.json is in the repository");
    serde_json::from_str(&text).expect("vectors/crypto.json is JSON")
}

// RFC 8032 section 7.1, TEST 1.
const RFC8032_SECRET: &str = "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60";
const RFC8032_PUBLIC: &str = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
const RFC8032_SIGNATURE: &str = "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b";

// RFC 7748 section 6.1.
const ALICE_SECRET: &str = "77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a";
const ALICE_PUBLIC: &str = "8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a";
const BOB_SECRET: &str = "5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb";
const BOB_PUBLIC: &str = "de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f";
const SHARED: &str = "4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742";

#[test]
fn ed25519_matches_rfc8032_test_1() {
    // The Ed25519 key of a hybrid identity is the first 32 bytes of its 64-byte seed.
    let mut seed = [0u8; 64];
    seed[..32].copy_from_slice(&fixed::<32>(RFC8032_SECRET));
    let key = HybridSigningKey::from_bip39_seed(&seed);
    assert_eq!(
        &key.verifying_key().to_bytes()[..32],
        &fixed::<32>(RFC8032_PUBLIC)[..]
    );
    assert_eq!(key.sign_ed25519(b""), fixed::<64>(RFC8032_SIGNATURE));
}

#[test]
fn x25519_matches_rfc7748_section_6_1() {
    let alice = StaticSecret::from(fixed::<32>(ALICE_SECRET));
    let bob = StaticSecret::from(fixed::<32>(BOB_SECRET));
    let alice_public = PublicKey::from(&alice);
    let bob_public = PublicKey::from(&bob);
    assert_eq!(alice_public.to_bytes(), fixed::<32>(ALICE_PUBLIC));
    assert_eq!(bob_public.to_bytes(), fixed::<32>(BOB_PUBLIC));
    assert_eq!(
        alice.diffie_hellman(&bob_public).as_bytes(),
        &fixed::<32>(SHARED)
    );
    assert_eq!(
        bob.diffie_hellman(&alice_public).as_bytes(),
        &fixed::<32>(SHARED)
    );
}

#[test]
fn identity_matches_the_shared_vectors() {
    let vectors = shared_vectors();
    let identity = &vectors["identity"];
    let key = HybridSigningKey::from_bip39_seed(&fixed::<64>(identity["seed"].as_str().unwrap()));

    let public = key.verifying_key().to_bytes();
    assert_eq!(
        hex::encode(&public),
        identity["hybrid_public_key"].as_str().unwrap()
    );
    assert_eq!(
        hex::encode(&public[..32]),
        identity["node_id"].as_str().unwrap()
    );

    let ed = &identity["ed25519_sign"];
    let message = hex::decode(ed["message"].as_str().unwrap()).unwrap();
    assert_eq!(
        hex::encode(key.sign_ed25519(&message)),
        ed["signature"].as_str().unwrap()
    );

    // The Ed25519 half of the hybrid signature is the first 64 bytes; ML-DSA is not pinned here.
    let hybrid = &identity["sign"];
    let message = hex::decode(hybrid["message"].as_str().unwrap()).unwrap();
    let ed_half = hex::decode(&hybrid["signature"].as_str().unwrap()[..128]).unwrap();
    assert_eq!(key.sign_ed25519(&message).to_vec(), ed_half);
}
