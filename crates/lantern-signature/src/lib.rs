//! The signature of a release's installer, in the format of [minisign](https://jedisct1.github.io/minisign/).
//!
//! `lantern-sign` makes it with a secret key that is only on the maintainer's own computer. Lantern
//! knows the public half (`release.pub`) and installs no update without a signature that fits. So
//! someone who can publish releases on GitHub, but does not have that key, cannot update anybody.

use minisign_verify::{PublicKey, Signature};

/// The signature of `Lantern-1.2.3.msi` is `Lantern-1.2.3.msi.minisig`, next to it in the release.
pub const SUFFIX: &str = ".minisig";

/// More than any signature has.
pub const MAX_SIZE: usize = 4 << 10;

/// The public half of a key.
#[derive(Debug, PartialEq)]
pub struct Key(PublicKey);

impl Key {
    /// The key of Lantern's releases. `None` in a build from before there was one: it can check nothing.
    pub fn of_releases() -> Option<Key> {
        Key::parse(include_str!("../release.pub"))
    }

    /// The text of a `.pub` file.
    pub fn parse(text: &str) -> Option<Key> {
        PublicKey::decode(text).ok().map(Key)
    }

    /// Whether `signature` (the text of the `.minisig` file) was made with this key, for these very
    /// bytes under this file name. The name has the version in it: an old installer, properly signed
    /// back then, cannot be passed off as a new version.
    pub fn check(&self, file: &str, bytes: &[u8], signature: &str) -> Result<(), String> {
        let s = Signature::decode(signature).map_err(|_| format!("the signature of {file} cannot be read"))?;
        self.0.verify(bytes, &s, false).map_err(|_| format!("{file} is not signed with the key of Lantern's releases"))?;
        if s.trusted_comment() != comment(file) {
            return Err(format!("the signature of {file} is for another file ({})", s.trusted_comment()));
        }
        Ok(())
    }
}

/// What is signed along with the file itself.
pub fn comment(file: &str) -> String {
    format!("file:{file}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use minisign::{KeyAlgorithm, KeyPair};

    const FILE: &str = "Lantern-9.0.0.msi";

    fn new_key() -> (Key, KeyPair) {
        let pair = KeyPair::generate_unencrypted_keypair(KeyAlgorithm::Ed25519).unwrap();
        (Key::parse(&pair.pk.to_box().unwrap().into_string()).unwrap(), pair)
    }

    fn sign(pair: &KeyPair, bytes: &[u8], comment: &str) -> String {
        minisign::sign(Some(&pair.pk), &pair.sk, bytes, Some(comment), None).unwrap().into_string()
    }

    #[test]
    fn only_the_signed_file_passes() {
        let (key, pair) = new_key();
        let good = sign(&pair, b"installer", &comment(FILE));
        assert!(good.len() < MAX_SIZE);
        assert_eq!(key.check(FILE, b"installer", &good), Ok(()));
        assert_eq!(key.check(FILE, b"installer", &good.replace('\n', "\r\n")), Ok(()));
        assert!(key.check(FILE, b"Installer", &good).unwrap_err().contains("not signed"));
        assert!(key.check(FILE, b"", &good).is_err());
        for bad in ["", "x", "<html>", &good[..good.len() / 2]] {
            assert!(key.check(FILE, b"installer", bad).unwrap_err().contains("cannot be read"), "{bad}");
        }
    }

    #[test]
    fn another_key_does_not_pass() {
        let (key, _) = new_key();
        let (_, other) = new_key();
        assert!(key.check(FILE, b"installer", &sign(&other, b"installer", &comment(FILE))).unwrap_err().contains("not signed"));
    }

    #[test]
    fn an_old_installer_is_not_a_new_version() {
        let (key, pair) = new_key();
        let old = sign(&pair, b"old installer", &comment("Lantern-8.0.0.msi"));
        assert_eq!(key.check("Lantern-8.0.0.msi", b"old installer", &old), Ok(()));
        assert!(key.check(FILE, b"old installer", &old).unwrap_err().contains("another file"));
        // Renaming it in the signature breaks the signature.
        assert!(key.check(FILE, b"old installer", &old.replace("8.0.0", "9.0.0")).unwrap_err().contains("not signed"));
    }

    #[test]
    fn the_key_in_the_repository_is_one() {
        // Empty until the first key is made, but never something that cannot be read.
        assert!(include_str!("../release.pub").trim().is_empty() || Key::of_releases().is_some());
    }
}
