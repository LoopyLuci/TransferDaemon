//! Opens a copy of a real data folder the way the daemon does at start, to check that this build reads key files
//! and stores written by older daemons. Ignored by default: it needs a folder and, for DPAPI-sealed files, the
//! Windows account that wrote them.
//!
//! ```text
//! TRANSFERD_COMPAT_DIR=C:\path\to\copy cargo test -p transferd --test key_compat_real_data -- --ignored --nocapture
//! ```
//!
//! Point it at a copy: a key file in an old format is rewritten in the current one when it is read.

use std::path::PathBuf;
use std::sync::Arc;

use parking_lot::Mutex;
use transferd_lib::{phrase_cache, unlock_from_cache, DaemonState};

#[test]
#[ignore = "needs TRANSFERD_COMPAT_DIR pointing at a copy of a data folder"]
fn a_copied_data_folder_unlocks_with_its_identity_contacts_and_node_key() {
    let Some(dir) = std::env::var_os("TRANSFERD_COMPAT_DIR").map(PathBuf::from) else {
        eprintln!("SKIP: TRANSFERD_COMPAT_DIR is not set");
        return;
    };
    let state = DaemonState::with_store_and_phrase(
        dir.join("user_data.enc"),
        transferd_store::StoreParams::production(),
        dir.join("user_data.phrase"),
    );
    let state = Arc::new(Mutex::new(state));
    assert!(
        unlock_from_cache(&state),
        "the phrase cache opens the store"
    );
    {
        let s = state.lock();
        let identity = s.identity.as_ref().expect("an identity");
        println!(
            "identity: {} ({} contact(s))",
            identity.display_name,
            s.contacts.len()
        );
    }

    let node_key = dir.join("overlay").join("node.key");
    if node_key.exists() {
        let text = phrase_cache::read(&node_key).expect("the node key opens");
        let seed = hex::decode(text.trim()).expect("hex");
        assert_eq!(seed.len(), 64, "a 64-byte node seed");
        println!("node key: opened ({} bytes)", seed.len());
    }
}
