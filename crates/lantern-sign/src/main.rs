//! Signs a draft release of Lantern and publishes it, on the maintainer's own computer:
//!
//! ```text
//! cargo run -p lantern-sign -- key              once: make the key
//! cargo run -p lantern-sign -- release v1.2.3   sign the draft GitHub made for this tag and publish it
//! ```
//!
//! The secret key stays outside the repository, encrypted with a password (see [`key_file`]). Its public
//! half is `crates/lantern-signature/release.pub`, which is built into Lantern.
//!
//! What is signed is what GitHub built, so [`check_draft`] first makes sure of that as far as it can be
//! seen from here. Everything on GitHub goes through its command line tool, `gh`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use lantern_signature::Key;
use minisign::{KeyAlgorithm, KeyPair, PublicKey, SecretKey, SecretKeyBox};
use serde::Deserialize;
use sha2::{Digest, Sha256};

const REPOSITORY: &str = "maghofer/lantern";
/// Who uploads the files of a draft: the release job in `.github/workflows/ci.yml`.
const BUILDER: &str = "github-actions[bot]";
const PUBLIC_KEY: &str = "crates/lantern-signature/release.pub";
const MIN_PASSWORD: usize = 8;

const USAGE: &str = "\
Signs a draft release of Lantern and publishes it.

  cargo run -p lantern-sign -- key               make the key (once)
  cargo run -p lantern-sign -- release v1.2.3    sign the draft for this tag and publish it";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let r = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["key"] => make_key(),
        ["release", tag] => release(tag),
        _ => Err(USAGE.into()),
    };
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

/// The repository this was built in.
fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The secret key: `LANTERN_SIGN_KEY`, else `.lantern-sign\release.key` in the user's folder. Not in
/// `%APPDATA%`, which is not the real one for programs started by some packaged apps.
fn key_file() -> Result<PathBuf, String> {
    if let Some(f) = std::env::var_os("LANTERN_SIGN_KEY").filter(|f| !f.is_empty()) {
        return Ok(f.into());
    }
    let home = std::env::home_dir().ok_or("cannot find your user folder")?;
    Ok(home.join(".lantern-sign").join("release.key"))
}

fn ask(prompt: &str) -> Result<String, String> {
    rpassword::prompt_password(prompt).map_err(|e| format!("cannot ask for the password: {e}"))
}

fn make_key() -> Result<(), String> {
    let secret = key_file()?;
    let public = root().join(PUBLIC_KEY);
    if secret.exists() {
        return Err(format!("There is a key already: {}. Nothing was changed.", secret.display()));
    }
    if std::fs::read_to_string(&public).is_ok_and(|t| !t.trim().is_empty()) {
        return Err(format!("{PUBLIC_KEY} has a key already. Every Lantern out there trusts only that one, so nothing was changed."));
    }
    println!("This makes the key that signs Lantern's releases. Choose a password for it, best several words.");
    let password = ask("Password: ")?;
    if password.chars().count() < MIN_PASSWORD {
        return Err(format!("The password needs at least {MIN_PASSWORD} characters. Nothing was changed."));
    }
    if ask("Password again: ")? != password {
        return Err("The passwords are not the same. Nothing was changed.".into());
    }
    let (secret_text, public_text) = new_key(password)?;

    let cannot_write = |f: &Path, e: std::io::Error| format!("cannot write {}: {e}", f.display());
    if let Some(dir) = secret.parent() {
        std::fs::create_dir_all(dir).map_err(|e| cannot_write(dir, e))?;
    }
    // Never over an existing one.
    let mut f = std::fs::File::create_new(&secret).map_err(|e| cannot_write(&secret, e))?;
    f.write_all(secret_text.as_bytes()).and_then(|()| f.sync_all()).map_err(|e| cannot_write(&secret, e))?;
    std::fs::write(&public, public_text).map_err(|e| cannot_write(&public, e))?;

    println!();
    println!("Secret key: {}", secret.display());
    println!("  Keep a copy somewhere safe, and the password too. Without them you cannot sign the next");
    println!("  release, and nobody can restore them. Never put this file on GitHub.");
    println!("Public key: {PUBLIC_KEY}");
    println!("  Commit this one: it is built into Lantern.");
    Ok(())
}

/// The secret key, encrypted, and its public half, as the texts of their files.
fn new_key(password: String) -> Result<(String, String), String> {
    let failed = |e: minisign::PError| format!("cannot make a key: {e}");
    // Ed25519, not the library's default: every version of minisign can check it.
    let pair = KeyPair::generate_encrypted_keypair(KeyAlgorithm::Ed25519, Some(password)).map_err(failed)?;
    let secret = pair.sk.to_box(Some("secret key of Lantern's releases, encrypted")).map_err(failed)?;
    Ok((secret.into_string(), pair.pk.to_box().map_err(failed)?.into_string()))
}

#[derive(Debug, Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    assets: Vec<Asset>,
}

#[derive(Debug, Deserialize)]
struct Asset {
    name: String,
    size: u64,
    /// `sha256:<hex>`; GitHub computes it when the file is uploaded.
    digest: Option<String>,
    uploader: Option<User>,
}

#[derive(Debug, Deserialize)]
struct User {
    login: String,
}

fn release(tag: &str) -> Result<(), String> {
    let version = version_of(tag).ok_or_else(|| format!("{tag} is not a tag like v1.2.3"))?;
    let file = format!("Lantern-{version}.msi");
    let secret = key_file()?;
    let secret_text = std::fs::read_to_string(&secret).map_err(|e| format!("cannot read your key {}: {e}", secret.display()))?;

    let commit = git(&["rev-parse", "--verify", "--quiet", &format!("refs/tags/{tag}^{{commit}}")])
        .map_err(|_| format!("There is no tag {tag} in this clone. If you did not make it here: git fetch origin tag {tag}"))?;
    let on_github = gh(&["api", &format!("repos/{REPOSITORY}/commits/{tag}"), "--jq", ".sha"])?;
    if commit != on_github {
        return Err(format!("Not signed: {tag} is commit {commit} here, but {on_github} on GitHub."));
    }
    // This release's Lantern checks the next one with the key built into it, so it has to be this one.
    let key = git(&["show", &format!("{commit}:{PUBLIC_KEY}")])
        .ok()
        .and_then(|t| Key::parse(&t))
        .ok_or_else(|| format!("Not signed: there is no key in {PUBLIC_KEY} at {tag}."))?;

    let releases = gh(&["api", &format!("repos/{REPOSITORY}/releases?per_page=100")])?;
    let releases: Vec<Release> = serde_json::from_str(&releases).map_err(|e| format!("cannot read the list of releases: {e}"))?;
    let installer = check_draft(&releases, tag, &file)?;

    println!("Downloading {file} ({:.1} MB)…", installer.size as f64 / 1e6);
    let dir = Folder::new()?;
    gh(&["release", "download", tag, "-R", REPOSITORY, "--pattern", &file, "--dir", &dir.0.to_string_lossy()])?;
    let bytes = std::fs::read(dir.0.join(&file)).map_err(|e| format!("cannot read the download: {e}"))?;
    let sum = hex(&Sha256::digest(&bytes));
    if installer.digest.as_deref() != Some(&format!("sha256:{sum}")) {
        return Err(format!("Not signed: the download of {file} does not match GitHub's checksum."));
    }

    println!();
    println!("Lantern {version}");
    println!("  commit   {}", git(&["log", "-1", "--format=%h %s", &commit])?);
    println!("  SHA-256  {sum}");
    println!("The password signs it and publishes the release for everyone. Ctrl+C stops here.");
    let signature = sign(&unlock(&secret_text)?, &key, &file, &bytes)?;

    let signature_file = dir.0.join(format!("{file}{}", lantern_signature::SUFFIX));
    std::fs::write(&signature_file, signature).map_err(|e| format!("cannot write {}: {e}", signature_file.display()))?;
    // Over one from an attempt that did not get to the end.
    gh(&["release", "upload", tag, &signature_file.to_string_lossy(), "-R", REPOSITORY, "--clobber"])?;
    println!("Signed.");
    gh(&["release", "edit", tag, "-R", REPOSITORY, "--draft=false", "--latest"])
        .map_err(|e| format!("The draft is signed, but could not be published. Run this again.\n{e}"))?;
    println!("Published: https://github.com/{REPOSITORY}/releases/tag/{tag}");
    Ok(())
}

/// `1.2.3` of `v1.2.3`, the only kind of tag that is a release of Lantern.
fn version_of(tag: &str) -> Option<&str> {
    let version = tag.strip_prefix('v')?;
    let parts: Vec<&str> = version.split('.').collect();
    let number = |p: &&str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
    (parts.len() == 3 && parts.iter().all(number)).then_some(version)
}

/// The installer of the one draft for `tag`, if everything in it comes from the release job. A file put
/// there by hand, by whoever is signed in as the maintainer, is not what GitHub built.
fn check_draft<'a>(releases: &'a [Release], tag: &str, file: &str) -> Result<&'a Asset, String> {
    let found: Vec<&Release> = releases.iter().filter(|r| r.tag_name == tag).collect();
    let draft = match found[..] {
        [] => return Err(format!("There is no draft release for {tag} yet. GitHub makes it once the tag is pushed and the tests have passed.")),
        [r] if r.draft => r,
        [_] => return Err(format!("{tag} is published already.")),
        _ => return Err(format!("There are {} releases for {tag}. Delete the wrong ones on GitHub first.", found.len())),
    };
    let signature = format!("{file}{}", lantern_signature::SUFFIX);
    for a in draft.assets.iter().filter(|a| a.name != signature) {
        let by = a.uploader.as_ref().map_or("somebody unknown", |u| &u.login);
        if by != BUILDER {
            return Err(format!("Not signed: {} in the draft was uploaded by {by}, not by the build on GitHub.", a.name));
        }
    }
    draft.assets.iter().find(|a| a.name == file).ok_or_else(|| format!("Not signed: there is no {file} in the draft."))
}

/// The key, once the password is right.
fn unlock(secret: &str) -> Result<SecretKey, String> {
    for _ in 0..3 {
        match open(secret, ask("Password: ")?) {
            Ok(key) => return Ok(key),
            Err(e) => eprintln!("{e}"),
        }
    }
    Err("Not signed.".into())
}

fn open(secret: &str, password: String) -> Result<SecretKey, String> {
    SecretKeyBox::from_string(secret).and_then(|b| b.into_secret_key(Some(password))).map_err(|e| format!("The key does not open: {e}"))
}

/// The text of the signature file, checked the way Lantern will check it.
fn sign(secret: &SecretKey, public: &Key, file: &str, bytes: &[u8]) -> Result<String, String> {
    let failed = |e: minisign::PError| format!("cannot sign: {e}");
    if Key::parse(&PublicKey::from_secret_key(secret).and_then(|k| k.to_box()).map_err(failed)?.into_string()).as_ref() != Some(public) {
        return Err(format!("Not signed: your key is not the one in {PUBLIC_KEY}."));
    }
    let comment = lantern_signature::comment(file);
    let s = minisign::sign(None, secret, bytes, Some(&comment), Some("signature of a Lantern release")).map_err(failed)?.into_string();
    public.check(file, bytes, &s)?;
    Ok(s)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn git(args: &[&str]) -> Result<String, String> {
    run(Command::new("git").arg("-C").arg(root()).args(args), "git")
}

fn gh(args: &[&str]) -> Result<String, String> {
    run(Command::new("gh").args(args), "GitHub's command line tool (gh)")
}

/// What the program printed, without the last line break.
fn run(c: &mut Command, name: &str) -> Result<String, String> {
    let out = c.output().map_err(|e| format!("cannot run {name}: {e}"))?;
    if !out.status.success() {
        return Err(format!("{name} failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

/// A folder of its own for the download, deleted at the end.
struct Folder(PathBuf);

impl Folder {
    fn new() -> Result<Folder, String> {
        let dir = std::env::temp_dir().join(format!("lantern-sign-{}", std::process::id()));
        std::fs::create_dir(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        Ok(Folder(dir))
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "Lantern-9.0.0.msi";

    #[test]
    fn tags() {
        assert_eq!(version_of("v0.10.2"), Some("0.10.2"));
        for bad in ["0.10.2", "v0.10", "v0.10.2-beta", "v0.10.2.1", "v0..2", "ffmpeg-8.1.4-1", "v+1.2.3", ""] {
            assert_eq!(version_of(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_key_opens_with_its_password_only_and_signs_for_lantern() {
        let (secret, public) = new_key("correct horse".into()).unwrap();
        assert!(open(&secret, "wrong horse".into()).is_err());
        assert!(open(&secret, String::new()).is_err());
        let key = open(&secret, "correct horse".into()).unwrap();
        let public = Key::parse(&public).unwrap();
        let s = sign(&key, &public, FILE, b"installer").unwrap();
        assert_eq!(public.check(FILE, b"installer", &s), Ok(()));
        assert!(public.check(FILE, b"another", &s).is_err());

        let other = Key::parse(&new_key("correct horse".into()).unwrap().1).unwrap();
        assert!(sign(&key, &other, FILE, b"installer").unwrap_err().contains("your key is not the one"));
    }

    #[test]
    fn only_a_draft_the_build_made() {
        let release = |tag: &str, draft: bool, assets: &str| format!(r#"{{"tag_name":"{tag}","draft":{draft},"assets":[{assets}]}}"#);
        let asset = |name: &str, by: &str| format!(r#"{{"name":"{name}","size":5,"digest":"sha256:ab","uploader":{{"login":"{by}"}}}}"#);
        let check = |list: &[String]| {
            let all: Vec<Release> = serde_json::from_str(&format!("[{}]", list.join(","))).unwrap();
            check_draft(&all, "v9.0.0", FILE).map(|a| a.name.clone())
        };
        let (msi, sums) = (asset(FILE, BUILDER), asset("SHA256SUMS.txt", BUILDER));
        let good = release("v9.0.0", true, &format!("{sums},{msi}"));
        let old = release("v8.0.0", false, "");
        assert_eq!(check(&[old.clone(), good.clone()]), Ok(FILE.into()));
        // A signature from an attempt that did not get to the end.
        let signed = release("v9.0.0", true, &format!("{msi},{}", asset("Lantern-9.0.0.msi.minisig", "maghofer")));
        assert_eq!(check(&[signed]), Ok(FILE.into()));

        assert!(check(&[old]).unwrap_err().contains("no draft"));
        assert!(check(&[good.clone(), good]).unwrap_err().contains("2 releases"));
        assert!(check(&[release("v9.0.0", false, &msi)]).unwrap_err().contains("published already"));
        assert!(check(&[release("v9.0.0", true, &sums)]).unwrap_err().contains("no Lantern-9.0.0.msi"));
        assert!(check(&[release("v9.0.0", true, &asset(FILE, "maghofer"))]).unwrap_err().contains("uploaded by maghofer"));
        assert!(check(&[release("v9.0.0", true, &format!("{msi},{}", asset("more.exe", "maghofer")))]).unwrap_err().contains("more.exe"));
        let unknown = format!(r#"{{"name":"{FILE}","size":5,"digest":null,"uploader":null}}"#);
        assert!(check(&[release("v9.0.0", true, &unknown)]).unwrap_err().contains("unknown"));
    }
}
