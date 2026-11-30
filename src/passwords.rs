//! Checking stored password hashes: Cadmus's own Argon2 PHC strings, and the common
//! `algorithm$...` formats of imported accounts, so that they keep their passwords. A password
//! that matches a hash in another format is hashed again with Argon2 at login.

use argon2::Argon2;
use argon2::password_hash::PasswordVerifier;
use argon2::password_hash::phc::PasswordHash;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;

use crate::auth::constant_time_eq;

/// Whether a password matches a stored hash.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum Verdict {
    /// It does not match, or the hash is in a format Cadmus does not know.
    No,
    /// It matches an Argon2 hash in Cadmus's format.
    Yes,
    /// It matches a hash in another format, which should be replaced by an Argon2 one.
    Outdated,
}

impl Verdict {
    pub(crate) fn matches(self) -> bool {
        self != Self::No
    }
}

/// No real hash uses more rounds than this; a larger number would only slow logins down.
const MAX_ROUNDS: u32 = 100_000_000;

/// Checks `password` against `stored`: an Argon2 PHC string (`$argon2id$...`) or an imported
/// hash (`pbkdf2_sha256$...`, `pbkdf2_sha1$...`, `argon2$argon2id$...`).
pub(crate) fn verify(password: &str, stored: &str) -> Verdict {
    if stored.starts_with('$') {
        return if argon2_matches(password, stored) {
            Verdict::Yes
        } else {
            Verdict::No
        };
    }
    let Some((algorithm, rest)) = stored.split_once('$') else {
        return Verdict::No;
    };
    let matches = match algorithm {
        // A PHC string behind an `argon2` prefix.
        "argon2" => argon2_matches(password, &format!("${rest}")),
        "pbkdf2_sha256" => pbkdf2_matches::<sha2::Sha256>(password, rest),
        "pbkdf2_sha1" => pbkdf2_matches::<sha1::Sha1>(password, rest),
        _ => false,
    };
    if matches {
        Verdict::Outdated
    } else {
        Verdict::No
    }
}

/// Whether `stored` is in a format [`verify`] knows, so that an account with it can log in.
pub(crate) fn is_known(stored: &str) -> bool {
    if stored.starts_with('$') {
        return PasswordHash::new(stored).is_ok();
    }
    matches!(
        stored.split_once('$'),
        Some(("argon2" | "pbkdf2_sha256" | "pbkdf2_sha1", _))
    )
}

fn argon2_matches(password: &str, phc: &str) -> bool {
    PasswordHash::new(phc).is_ok_and(|hash| {
        Argon2::default()
            .verify_password(password.as_bytes(), &hash)
            .is_ok()
    })
}

/// `<rounds>$<salt>$<base64 of the derived key>`.
fn pbkdf2_matches<D: pbkdf2::hmac::EagerHash>(password: &str, rest: &str) -> bool {
    let mut parts = rest.splitn(3, '$');
    let (Some(rounds), Some(salt), Some(expected)) = (parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let Some(rounds) = rounds
        .parse::<u32>()
        .ok()
        .filter(|r| (1..=MAX_ROUNDS).contains(r))
    else {
        return false;
    };
    let Ok(expected) = STANDARD.decode(expected) else {
        return false;
    };
    if expected.is_empty() || expected.len() > 64 {
        return false;
    }
    let mut derived = vec![0_u8; expected.len()];
    pbkdf2::pbkdf2_hmac::<D>(password.as_bytes(), salt.as_bytes(), rounds, &mut derived);
    constant_time_eq(&derived, &expected)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Computed independently with Python's `hashlib.pbkdf2_hmac`, in the
    // `algorithm$rounds$salt$base64` layout.
    const PBKDF2_SHA256: &str =
        "pbkdf2_sha256$1000$saltsaltsalt$F7o7+5VTVzFAO998X6s3AHrDsJVdMiIlgndIMe19NvY=";
    const PBKDF2_SHA1: &str = "pbkdf2_sha1$500$pepper$OPX2bFmlbPQQmfSMbQHnVdlghnM=";

    #[test]
    fn pbkdf2_hashes_match_and_are_outdated() {
        assert_eq!(verify("correct horse", PBKDF2_SHA256), Verdict::Outdated);
        assert_eq!(verify("wrong horse", PBKDF2_SHA256), Verdict::No);
        assert_eq!(verify("hunter2", PBKDF2_SHA1), Verdict::Outdated);
        assert_eq!(verify("hunter3", PBKDF2_SHA1), Verdict::No);
    }

    #[test]
    fn argon2_hashes_match_in_either_format() {
        let phc = crate::auth::hash_password("correct horse").unwrap();
        assert_eq!(verify("correct horse", &phc), Verdict::Yes);
        assert_eq!(verify("wrong", &phc), Verdict::No);
        let prefixed = format!("argon2{phc}");
        assert_eq!(verify("correct horse", &prefixed), Verdict::Outdated);
        assert!(is_known(&phc) && is_known(&prefixed) && is_known(PBKDF2_SHA256));
    }

    #[test]
    fn malformed_and_unknown_hashes_never_match() {
        for stored in [
            "",
            "!unusable",
            "md5$salt$abc",
            "pbkdf2_sha256$x$salt$abc",
            "pbkdf2_sha256$0$salt$abc",
            "pbkdf2_sha256$1000$salt$not base64!",
            "pbkdf2_sha256$1000$salt$",
            "pbkdf2_sha256$1000",
        ] {
            assert_eq!(verify("", stored), Verdict::No, "{stored}");
            assert_eq!(verify("x", stored), Verdict::No, "{stored}");
        }
        assert!(!is_known("md5$salt$abc") && !is_known("!unusable"));
    }
}
