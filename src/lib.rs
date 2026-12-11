pub mod audio;

/// Keep authenticated requests on the server selected by the user.
pub fn plex_redirects() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 10 {
            attempt.error("too many redirects")
        } else if attempt.previous().first().is_some_and(|first| first.origin() == attempt.url().origin()) {
            attempt.follow()
        } else {
            attempt.error("Plex redirected to a different server")
        }
    })
}

/// Fixed-length, filesystem-safe namespace. Don't put raw credentials in filenames.
pub fn library_scope(server_id: &str, url: &str, section: &str, token: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    let server = if server_id.is_empty() { url.trim_end_matches('/') } else { server_id };
    hash.update([server_id.is_empty() as u8]);
    for field in [server, section, token] {
        hash.update((field.len() as u64).to_le_bytes());
        hash.update(field);
    }
    format!("{:x}", hash.finalize())
}

#[cfg(test)]
mod tests {
    use super::library_scope;

    #[test]
    fn scope_follows_server_across_networks_but_separates_libraries_and_accounts() {
        let a = library_scope("one", "lan", "1", "token");
        assert_eq!(a, library_scope("one", "wan", "1", "token"));
        assert_ne!(a, library_scope("two", "lan", "1", "token"));
        assert_ne!(a, library_scope("one", "lan", "2", "token"));
        assert_ne!(a, library_scope("one", "lan", "1", "other"));
        assert_ne!(library_scope("", "lan", "1", "token"), library_scope("", "wan", "1", "token"));
    }
}
