//! Secret storage for saved-site passwords and key passphrases on macOS:
//! the user's keychain, through Apple's Security framework.
//!
//! This is the macOS counterpart of `secrets.rs` and has the same three
//! calls. An item is a generic password whose service is our app id and
//! whose account is the opaque site id.
//!
//! The calls block: on the keychain itself and, the first time another
//! build of the app wants an item, on the system asking the user whether it
//! may. As in `secrets.rs`, each one runs on a short-lived thread of its
//! own, so it is safe to call from GTK handlers and tokio tasks alike.

use security_framework::passwords::{
    delete_generic_password, get_generic_password, set_generic_password,
};

const SERVICE: &str = "io.github.theflyingjay.LinuxSCP";

/// `errSecItemNotFound`: the keychain has no such item.
const ITEM_NOT_FOUND: i32 = -25300;

pub type Error = security_framework::base::Error;

fn run<T, F>(f: F) -> Result<T, Error>
where
    F: FnOnce() -> Result<T, Error> + Send,
    T: Send,
{
    std::thread::scope(|scope| scope.spawn(f).join().expect("keychain thread panicked"))
}

/// Remove the item for the site; not an error if there is none.
fn clear(site_id: &str) -> Result<(), Error> {
    match delete_generic_password(SERVICE, site_id) {
        Err(err) if err.code() != ITEM_NOT_FOUND => Err(err),
        _ => Ok(()),
    }
}

/// Store (or replace) the secret for a site. An empty secret clears it.
pub fn set(site_id: &str, secret: &str) -> Result<(), Error> {
    run(|| {
        if secret.is_empty() {
            return clear(site_id);
        }
        // Adds the item, or changes the password of the one that is there.
        set_generic_password(SERVICE, site_id, secret.as_bytes())
    })
}

/// Fetch the secret for a site, if one is stored.
pub fn get(site_id: &str) -> Option<String> {
    run(|| get_generic_password(SERVICE, site_id))
        .ok()
        .and_then(|secret| String::from_utf8(secret).ok())
}

/// Delete the secret for a site (no error if absent).
pub fn delete(site_id: &str) {
    let _ = run(|| clear(site_id));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stores, replaces, reads and removes a secret in the keychain of
    /// whoever runs the test. Ignored by default: on a Mac in use it would
    /// make the system ask for permission. CI runs it with a keychain made
    /// for the purpose.
    #[test]
    #[ignore = "writes to the user's keychain"]
    fn a_secret_round_trips_through_the_keychain() {
        let site = format!("linuxscp-test-{}", std::process::id());
        delete(&site);
        assert_eq!(get(&site), None);

        set(&site, "first pässword").unwrap();
        assert_eq!(get(&site).as_deref(), Some("first pässword"));

        // Storing again replaces what was there.
        set(&site, "second").unwrap();
        assert_eq!(get(&site).as_deref(), Some("second"));

        // An empty secret clears it, and so does delete; neither minds
        // that there is nothing left to remove.
        set(&site, "").unwrap();
        assert_eq!(get(&site), None);
        delete(&site);
        assert_eq!(get(&site), None);
    }
}
