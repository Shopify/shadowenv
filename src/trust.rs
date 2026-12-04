use crate::{get_current_dir_or_exit, loader};
use anyhow::Error;
use ed25519_dalek::{Signature, SigningKey};
use rand::{rngs::OsRng, RngCore};
use std::{
    convert::TryInto,
    env,
    fmt::Display,
    fs::{self, OpenOptions, Permissions},
    io::{prelude::*, ErrorKind},
    os::unix::{
        ffi::OsStrExt,
        fs::{OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};
use thiserror::Error as ThisError;

#[derive(ThisError, Debug)]
#[error("no shadowenv found")]
pub struct NoShadowenv;

#[derive(ThisError, Debug)]
pub struct NotTrusted {
    pub untrusted_directories: Vec<String>,
}

impl Display for NotTrusted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.untrusted_directories.as_slice() {
            [single] => write!(f, "directory: '{}' contains untrusted shadowenv program: `shadowenv help trust` to learn more.", single)?,
            multi => {
                write!(f, "The following directories contain untrusted shadowenv programs (see `shadowenv help trust` to learn more):\n{}", multi.join("\n"))?
            },
        };

        Ok(())
    }
}

const KEY_LEN: usize = 32;
const V3_TAG_LEN: usize = blake3::OUT_LEN;
const V2_SIG_LEN: usize = 64;

const V3_FINGERPRINT_DOMAIN: &[u8] = b"shadowenv-trust-v3-fingerprint\0";
const V3_TRUST_DOMAIN: &[u8] = b"shadowenv-trust-v3-path\0";

struct TrustKey([u8; KEY_LEN]);

impl TrustKey {
    fn from_bytes(bytes: [u8; KEY_LEN]) -> Self {
        Self(bytes)
    }

    fn generate() -> Self {
        let mut bytes = [0u8; KEY_LEN];
        OsRng.fill_bytes(&mut bytes);
        Self(bytes)
    }

    fn as_bytes(&self) -> &[u8; KEY_LEN] {
        &self.0
    }

    fn mac(&self, domain: &[u8]) -> blake3::Hasher {
        let mut hasher = blake3::Hasher::new_keyed(&self.0);
        hasher.update(domain);
        hasher
    }

    fn fingerprint(&self) -> String {
        let tag = self.mac(V3_FINGERPRINT_DOMAIN).finalize();
        hex::encode(&tag.as_bytes()[..4])
    }

    fn sign_path(&self, root: &Path) -> [u8; V3_TAG_LEN] {
        let mut hasher = self.mac(V3_TRUST_DOMAIN);
        hasher.update(root.as_os_str().as_bytes());
        *hasher.finalize().as_bytes()
    }

    fn verify_path(&self, root: &Path, tag: &[u8]) -> bool {
        let Ok(tag_bytes) = <[u8; V3_TAG_LEN]>::try_from(tag) else {
            return false;
        };
        let mut hasher = self.mac(V3_TRUST_DOMAIN);
        hasher.update(root.as_os_str().as_bytes());
        // `blake3::Hash::eq` is constant-time.
        hasher.finalize() == blake3::Hash::from_bytes(tag_bytes)
    }
}

fn config_dir() -> Result<PathBuf, Error> {
    config_dir_from_home(&env::var("HOME")?)
}

fn config_dir_from_home(home: &str) -> Result<PathBuf, Error> {
    let path = PathBuf::from(home);
    if !path.is_absolute() {
        return Err(anyhow::anyhow!("HOME must be an absolute path"));
    }
    Ok(path.join(".config").join("shadowenv"))
}

pub fn ensure_dir_tree_trusted(roots: &[PathBuf]) -> Result<(), Error> {
    let dir = config_dir()?;
    ensure_dir_tree_trusted_in(&dir, roots)
}

fn ensure_dir_tree_trusted_in(config_dir: &Path, roots: &[PathBuf]) -> Result<(), Error> {
    let v3_result = load_or_generate_key_at(&config_dir.join("trust-key-v3"));
    let v3_key = v3_result.as_ref().ok();
    // Lazily loaded only if a directory lacks a valid v3 trust file.
    let mut legacy_v2: Option<Option<SigningKey>> = None;

    let mut untrusted = vec![];
    for root in roots {
        if let Some(key) = v3_key {
            if is_dir_trusted(key, root)? {
                continue;
            }
        }

        let v2_signer = match &legacy_v2 {
            Some(cached) => cached.as_ref(),
            None => {
                let loaded = load_legacy_v2_signer_at(&config_dir.join("trust-key-v2"));
                legacy_v2.insert(loaded).as_ref()
            }
        };

        if let Some(v2) = v2_signer {
            if is_dir_trusted_v2(v2, root)? {
                // Best-effort upgrade to v3 so future prompts avoid Ed25519; skip when the v3
                // key could not be created (e.g. read-only config dir) or when the path is
                // non-UTF-8 (where v2's lossy display string does not identify a unique path).
                if let Some(key) = v3_key {
                    if root.to_str().is_some() {
                        let _ = write_trust_file(key, root);
                    }
                }
                continue;
            }
        }

        untrusted.push(root.to_string_lossy().to_string());
    }

    if untrusted.is_empty() {
        Ok(())
    } else if let Err(err) = v3_result {
        if legacy_v2.flatten().is_some() {
            Err(NotTrusted {
                untrusted_directories: untrusted,
            }
            .into())
        } else {
            Err(err)
        }
    } else {
        Err(NotTrusted {
            untrusted_directories: untrusted,
        }
        .into())
    }
}

fn is_dir_trusted(key: &TrustKey, root: &Path) -> Result<bool, Error> {
    let path = trust_file_v3(root, &key.fingerprint());
    let r_o_bytes: Result<Option<Vec<u8>>, Error> = match read_trust_file(&path, V3_TAG_LEN) {
        Ok(bytes) => Ok(bytes),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    };

    match r_o_bytes? {
        None => Ok(false),
        Some(bytes) => Ok(key.verify_path(root, &bytes)),
    }
}

/// Reads a trust file from a directory that may not be trusted yet, so its contents are the
/// attacker's: refuse anything but a regular file (a symlink to one is fine; one to `/dev/zero`
/// or a FIFO is not, and the FIFO mustn't block) and read no more than one byte past the expected
/// length.
fn read_trust_file(path: &Path, expected_len: usize) -> std::io::Result<Option<Vec<u8>>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Ok(None);
    }
    let cap = expected_len + 1;
    let mut bytes = Vec::with_capacity(cap);
    file.take(cap as u64).read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

/// Opens an existing key file on a single file descriptor, validates it is a regular file,
/// tightens overly permissive modes to `0o600`, and reads at most `max_len + 1` bytes.
fn read_key_file(path: &Path, max_len: usize, nofollow: bool) -> std::io::Result<Vec<u8>> {
    let flags = libc::O_NONBLOCK | if nofollow { libc::O_NOFOLLOW } else { 0 };
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "key is not a regular file",
        ));
    }
    if meta.permissions().mode() & 0o077 != 0 {
        let _ = file.set_permissions(Permissions::from_mode(0o600));
    }
    let cap = max_len + 1;
    let mut bytes = Vec::with_capacity(cap);
    file.take(cap as u64).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn load_key_at(path: &Path) -> Result<Option<TrustKey>, Error> {
    match read_key_file(path, KEY_LEN, true) {
        Ok(bytes) => {
            let key_bytes: [u8; KEY_LEN] = bytes
                .as_slice()
                .try_into()
                .map_err(|_| anyhow::anyhow!("Invalid key length"))?;
            Ok(Some(TrustKey::from_bytes(key_bytes)))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn load_or_generate_key_at(path: &Path) -> Result<TrustKey, Error> {
    if let Some(key) = load_key_at(path)? {
        return Ok(key);
    }

    let key = TrustKey::generate();
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("trust key path has no parent"))?;
    fs::create_dir_all(parent)?;

    // Write all 32 bytes to a private temp file, then publish atomically via `hard_link` so
    // concurrent first-run shells never observe a 0-byte key or overwrite each other's key.
    let mut nonce = [0u8; 8];
    OsRng.fill_bytes(&mut nonce);
    let tmp_path = parent.join(format!(
        ".trust-key-v3.tmp.{}.{}",
        std::process::id(),
        hex::encode(nonce)
    ));
    let write_result = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp_path)?;
        file.write_all(key.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(e.into());
    }

    let link_result = fs::hard_link(&tmp_path, path);
    let _ = fs::remove_file(&tmp_path);

    match link_result {
        Ok(()) => Ok(key),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => load_key_at(path)?
            .ok_or_else(|| anyhow::anyhow!("trust key disappeared during creation")),
        Err(e) => Err(e.into()),
    }
}

// Legacy v2 (Ed25519) verification for two-phase migration.
// Phase 2: remove these functions and drop `ed25519` / `ed25519-dalek` from Cargo.toml.
fn load_legacy_v2_signer_at(path: &Path) -> Option<SigningKey> {
    // Treat missing, unreadable, or corrupt legacy keys as absent so v3 still works.
    let bytes = read_key_file(path, 64, false).ok()?;
    // Older versions wrote the entire 64-byte keypair, newer ones wrote only the 32-byte private
    // key, so take only the first 32 bytes.
    let key_bytes: [u8; KEY_LEN] = bytes.get(..KEY_LEN)?.try_into().ok()?;
    Some(SigningKey::from_bytes(&key_bytes))
}

fn is_dir_trusted_v2(signer: &SigningKey, root: &Path) -> Result<bool, Error> {
    let pubkey = signer.verifying_key();
    let fingerprint = hex::encode(&pubkey.as_bytes()[0..4]);

    let d = root.display().to_string();
    let msg = d.as_bytes();

    let path = trust_file_v2(root, &fingerprint);
    let r_o_bytes: Result<Option<Vec<u8>>, Error> = match read_trust_file(&path, V2_SIG_LEN) {
        Ok(bytes) => Ok(bytes),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    };

    match r_o_bytes? {
        None => Ok(false),
        // A signature file of the wrong length can't be valid: treat it as no signature rather
        // than panicking on every prompt.
        Some(bytes) => match <[u8; V2_SIG_LEN]>::try_from(bytes.as_slice()) {
            Ok(bytes) => Ok(signer.verify(msg, &Signature::from_bytes(&bytes)).is_ok()),
            Err(_) => Ok(false),
        },
    }
}

/// Trust the closest parent shadowenv root to the current working dir and create a new trust file.
pub fn run() -> Result<(), Error> {
    let dir = get_current_dir_or_exit();
    let key = load_or_generate_key_at(&config_dir()?.join("trust-key-v3"))?;

    let roots = loader::find_shadowenv_paths(&dir)?;
    if roots.is_empty() {
        return Err(NoShadowenv {}.into());
    }

    // `roots`: Closer roots to current dir have lower indices, so we take the first element here.
    // Unwrap is safe: We're checking `is_empty` above.
    trust_dir(&key, roots.first().unwrap())?;
    Ok(())
}

/// Atomically writes the v3 trust file for `root`.
/// Uses a unique temp file + `rename` so readers never see a partial tag and a symlink planted
/// at the destination is replaced without being followed.
fn write_trust_file(key: &TrustKey, root: &Path) -> Result<(), Error> {
    let tag = key.sign_path(root);
    let path = trust_file_v3(root, &key.fingerprint());

    let mut nonce = [0u8; 8];
    OsRng.fill_bytes(&mut nonce);
    let tmp_path = root.join(format!(
        ".trust-v3.tmp.{}.{}",
        std::process::id(),
        hex::encode(nonce)
    ));

    let write_result = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(&tag)?;
        Ok(())
    })();
    if let Err(e) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(e.into());
    }

    if let Err(e) = fs::rename(&tmp_path, &path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e.into());
    }

    Ok(())
}

/// Trust the shadowenv dir at `root`. Assumes `root` points to a valid shadowenv directory.
fn trust_dir(key: &TrustKey, root: &Path) -> Result<(), Error> {
    write_trust_file(key, root)?;
    write_gitignore(root)?;
    Ok(())
}

fn write_gitignore(root: &Path) -> Result<(), Error> {
    let path = root.join(".gitignore");

    // Never write through a symlink planted here; a .gitignore that isn't a plain file is
    // someone's own arrangement, so leave it alone.
    if fs::symlink_metadata(&path).is_ok_and(|metadata| !metadata.is_file()) {
        return Ok(());
    }
    let r: Result<String, Error> = match fs::read_to_string(&path) {
        Ok(s) => Ok(s),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok("".to_string()),
        Err(e) => Err(e.into()),
    };
    let gitignore = r?;

    // is there a line reading one of: "*" "/*" ".*" "/.*" ?
    // If the latter, we likely wrote this file already, but we also encourage users to gitignore
    // *, so there's no need to clobber their changes if they've done so.
    let re = regex::Regex::new(r"(?m)^/?\.?\*$").unwrap();
    if !re.is_match(&gitignore) {
        let mut file = OpenOptions::new().append(true).create(true).open(path)?;
        // ignore all .*, except for .gitignore
        file.write_all(b"/.*\n!/.gitignore\n")?;
    }

    Ok(())
}

fn trust_file_v3(root: &Path, fingerprint: &str) -> PathBuf {
    root.join(format!(".trust-v3-{}", fingerprint))
}

fn trust_file_v2(root: &Path, fingerprint: &str) -> PathBuf {
    root.join(format!(".trust-{}", fingerprint))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::Signer;
    use std::ffi::OsStr;

    fn write_v2_trust(v2_signer: &SigningKey, root: &Path) -> PathBuf {
        let v2_fp = hex::encode(&v2_signer.verifying_key().as_bytes()[0..4]);
        let v2_sig = v2_signer.sign(root.to_string_lossy().as_bytes());
        let v2_file = trust_file_v2(root, &v2_fp);
        fs::write(&v2_file, v2_sig.to_bytes()).unwrap();
        v2_file
    }

    #[test]
    fn test_v3_known_answer() {
        let key = TrustKey::from_bytes([7; KEY_LEN]);
        let root = Path::new("/tmp/.shadowenv.d");
        assert_eq!(key.fingerprint(), "e05320bd");
        assert_eq!(
            hex::encode(key.sign_path(root)),
            "b9dac87b0d998a735b880ef1a0e438778ed92d0ab87c7ecb0b971ee6ee2a3e52"
        );
    }

    #[test]
    fn test_concurrent_key_creation_agrees_on_single_key() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("trust-key-v3");
        let keys: Vec<[u8; KEY_LEN]> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..8)
                .map(|_| s.spawn(|| *load_or_generate_key_at(&key_path).unwrap().as_bytes()))
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        for k in &keys[1..] {
            assert_eq!(k, &keys[0]);
        }
        assert_eq!(fs::read(&key_path).unwrap().as_slice(), &keys[0]);
    }

    #[test]
    fn test_trust_files_are_checked_not_trusted_blindly() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(loader::SHADOWENV_DIR_NAME);
        fs::create_dir(&root).unwrap();
        let key = TrustKey::from_bytes([7; KEY_LEN]);
        let fingerprint = key.fingerprint();

        assert!(!is_dir_trusted(&key, &root).unwrap());
        trust_dir(&key, &root).unwrap();
        assert!(is_dir_trusted(&key, &root).unwrap());

        // Moving the directory invalidates the trust tag.
        let moved = dir.path().join("moved").join(loader::SHADOWENV_DIR_NAME);
        fs::create_dir_all(moved.parent().unwrap()).unwrap();
        fs::rename(&root, &moved).unwrap();
        assert!(!is_dir_trusted(&key, &moved).unwrap());
        fs::rename(&moved, &root).unwrap();

        // A different key rejects the real tag (both directly and via file lookup).
        let other_key = TrustKey::from_bytes([8; KEY_LEN]);
        let real_tag = key.sign_path(&root);
        assert!(!other_key.verify_path(&root, &real_tag));
        let other_file = trust_file_v3(&root, &other_key.fingerprint());
        fs::write(&other_file, real_tag).unwrap();
        assert!(!is_dir_trusted(&other_key, &root).unwrap());
        fs::remove_file(&other_file).unwrap();

        // A malformed trust file (e.g. shipped in an untrusted checkout) means untrusted.
        for junk in [
            &b"short"[..],
            &[0; V3_TAG_LEN][..],
            &[0; V3_TAG_LEN + 1][..],
        ] {
            fs::write(trust_file_v3(&root, &fingerprint), junk).unwrap();
            assert!(!is_dir_trusted(&key, &root).unwrap());
        }
    }

    #[test]
    fn test_trust_files_are_never_written_through_symlinks() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(loader::SHADOWENV_DIR_NAME);
        fs::create_dir(&root).unwrap();
        let key = TrustKey::from_bytes([7; KEY_LEN]);
        let signature = trust_file_v3(&root, &key.fingerprint());

        // An unbounded or blocking "signature" must not hang the prompt.
        symlink("/dev/zero", &signature).unwrap();
        assert!(!is_dir_trusted(&key, &root).unwrap());
        fs::remove_file(&signature).unwrap();

        // Trusting replaces a planted link instead of writing to its target.
        let victim = dir.path().join("victim");
        fs::write(&victim, "precious").unwrap();
        symlink(&victim, &signature).unwrap();
        trust_dir(&key, &root).unwrap();
        assert_eq!(fs::read_to_string(&victim).unwrap(), "precious");
        assert!(is_dir_trusted(&key, &root).unwrap());

        // A symlink to a real trust file still counts, as it always has.
        let elsewhere = dir.path().join("signature");
        fs::rename(&signature, &elsewhere).unwrap();
        symlink(&elsewhere, &signature).unwrap();
        assert!(is_dir_trusted(&key, &root).unwrap());

        // A .gitignore that is a symlink is left alone, not written through.
        fs::remove_file(root.join(".gitignore")).unwrap();
        symlink(&victim, root.join(".gitignore")).unwrap();
        trust_dir(&key, &root).unwrap();
        assert_eq!(fs::read_to_string(&victim).unwrap(), "precious");
    }

    #[test]
    fn test_config_dir_rejects_empty_and_relative_home() {
        assert!(config_dir_from_home("").is_err());
        assert!(config_dir_from_home("relative/home").is_err());
        assert_eq!(
            config_dir_from_home("/Users/test").unwrap(),
            PathBuf::from("/Users/test/.config/shadowenv")
        );
    }

    #[test]
    fn test_v3_tags_distinguish_non_utf8_paths() {
        let key = TrustKey::from_bytes([7; KEY_LEN]);
        let p1 = Path::new(OsStr::from_bytes(b"/tmp/\x80/.shadowenv.d"));
        let p2 = Path::new(OsStr::from_bytes(b"/tmp/\x81/.shadowenv.d"));
        let tag1 = key.sign_path(p1);
        assert!(key.verify_path(p1, &tag1));
        assert!(!key.verify_path(p2, &tag1));
    }

    #[test]
    fn test_key_permissions_and_symlink_rejection() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("trust-key-v3");

        // Generated key has 0o600 permissions.
        let generated = load_or_generate_key_at(&key_path).unwrap();
        let mode = fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // Overly permissive existing key is tightened back to 0o600 on read.
        fs::set_permissions(&key_path, Permissions::from_mode(0o644)).unwrap();
        let reloaded = load_or_generate_key_at(&key_path).unwrap();
        assert_eq!(generated.as_bytes(), reloaded.as_bytes());
        let mode = fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // Wrong-length v3 key fails explicitly.
        let bad_key = dir.path().join("bad-v3");
        fs::write(&bad_key, [1u8; 16]).unwrap();
        assert!(load_or_generate_key_at(&bad_key).is_err());

        // Symlink at v3 key path is rejected without chmod'ing target.
        let victim = dir.path().join("victim");
        fs::write(&victim, [2u8; KEY_LEN]).unwrap();
        fs::set_permissions(&victim, Permissions::from_mode(0o644)).unwrap();
        let link = dir.path().join("link-v3");
        symlink(&victim, &link).unwrap();
        assert!(load_or_generate_key_at(&link).is_err());
        assert_eq!(
            fs::metadata(&victim).unwrap().permissions().mode() & 0o777,
            0o644
        );
    }

    #[test]
    fn test_v2_trust_auto_migrates_to_v3_without_touching_gitignore() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config");
        fs::create_dir(&cfg).unwrap();
        let root = dir.path().join(loader::SHADOWENV_DIR_NAME);
        fs::create_dir(&root).unwrap();

        // Seed a legacy 64-byte v2 Ed25519 keypair (verifying prefix slicing) and v2 sig.
        let v2_signer = SigningKey::from_bytes(&[9; KEY_LEN]);
        fs::write(cfg.join("trust-key-v2"), v2_signer.to_keypair_bytes()).unwrap();
        let v2_file = write_v2_trust(&v2_signer, &root);

        // First check generates trust-key-v3, accepts v2, writes .trust-v3-<fp>, and does not
        // create or mutate .gitignore during the prompt hook.
        ensure_dir_tree_trusted_in(&cfg, std::slice::from_ref(&root)).unwrap();
        let v3_key = load_or_generate_key_at(&cfg.join("trust-key-v3")).unwrap();
        assert!(is_dir_trusted(&v3_key, &root).unwrap());
        assert!(v2_file.exists());
        assert!(!root.join(".gitignore").exists());

        // Removing the v2 key and signature proves v3 alone now verifies the directory.
        fs::remove_file(cfg.join("trust-key-v2")).unwrap();
        fs::remove_file(&v2_file).unwrap();
        ensure_dir_tree_trusted_in(&cfg, std::slice::from_ref(&root)).unwrap();
    }

    #[test]
    fn test_v2_invalid_signature_is_not_migrated() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config");
        fs::create_dir(&cfg).unwrap();
        let root = dir.path().join(loader::SHADOWENV_DIR_NAME);
        fs::create_dir(&root).unwrap();

        let v2_signer = SigningKey::from_bytes(&[9; KEY_LEN]);
        fs::write(cfg.join("trust-key-v2"), v2_signer.to_bytes()).unwrap();
        let v2_fp = hex::encode(&v2_signer.verifying_key().as_bytes()[0..4]);
        fs::write(trust_file_v2(&root, &v2_fp), [0u8; V2_SIG_LEN]).unwrap();

        let err = ensure_dir_tree_trusted_in(&cfg, std::slice::from_ref(&root)).unwrap_err();
        assert!(err.downcast_ref::<NotTrusted>().is_some());
        let v3_key = load_or_generate_key_at(&cfg.join("trust-key-v3")).unwrap();
        assert!(!is_dir_trusted(&v3_key, &root).unwrap());
    }

    #[test]
    fn test_v2_corrupt_or_unreadable_key_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config");
        fs::create_dir(&cfg).unwrap();
        let root = dir.path().join(loader::SHADOWENV_DIR_NAME);
        fs::create_dir(&root).unwrap();

        // Corrupt (short) v2 key: treated as absent, returns NotTrusted rather than hard error.
        fs::write(cfg.join("trust-key-v2"), b"short").unwrap();
        let err = ensure_dir_tree_trusted_in(&cfg, std::slice::from_ref(&root)).unwrap_err();
        assert!(err.downcast_ref::<NotTrusted>().is_some());

        // Unreadable (directory) at trust-key-v2: also treated as absent.
        fs::remove_file(cfg.join("trust-key-v2")).unwrap();
        fs::create_dir(cfg.join("trust-key-v2")).unwrap();
        let err = ensure_dir_tree_trusted_in(&cfg, std::slice::from_ref(&root)).unwrap_err();
        assert!(err.downcast_ref::<NotTrusted>().is_some());
    }

    #[test]
    fn test_v2_migration_succeeds_even_if_dir_or_config_is_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config");
        fs::create_dir(&cfg).unwrap();
        let root = dir.path().join(loader::SHADOWENV_DIR_NAME);
        fs::create_dir(&root).unwrap();

        let v2_signer = SigningKey::from_bytes(&[9; KEY_LEN]);
        fs::write(cfg.join("trust-key-v2"), v2_signer.to_bytes()).unwrap();
        write_v2_trust(&v2_signer, &root);

        // Read-only config dir (cannot create trust-key-v3): v2 still verifies.
        fs::set_permissions(&cfg, Permissions::from_mode(0o555)).unwrap();
        let ro_cfg_result = ensure_dir_tree_trusted_in(&cfg, std::slice::from_ref(&root));
        fs::set_permissions(&cfg, Permissions::from_mode(0o755)).unwrap();
        ro_cfg_result.unwrap();

        // Read-only .shadowenv.d (cannot write .trust-v3-<fp>): v2 still verifies.
        fs::set_permissions(&root, Permissions::from_mode(0o555)).unwrap();
        let ro_dir_result = ensure_dir_tree_trusted_in(&cfg, std::slice::from_ref(&root));
        fs::set_permissions(&root, Permissions::from_mode(0o755)).unwrap();
        ro_dir_result.unwrap();
    }

    #[test]
    fn test_multi_root_mixed_v3_v2_and_untrusted() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config");
        fs::create_dir(&cfg).unwrap();

        let v3_root = dir.path().join("a").join(loader::SHADOWENV_DIR_NAME);
        let v2_root = dir.path().join("b").join(loader::SHADOWENV_DIR_NAME);
        let untrusted_root = dir.path().join("c").join(loader::SHADOWENV_DIR_NAME);
        for r in [&v3_root, &v2_root, &untrusted_root] {
            fs::create_dir_all(r).unwrap();
        }

        let v3_key = load_or_generate_key_at(&cfg.join("trust-key-v3")).unwrap();
        trust_dir(&v3_key, &v3_root).unwrap();

        let v2_signer = SigningKey::from_bytes(&[9; KEY_LEN]);
        fs::write(cfg.join("trust-key-v2"), v2_signer.to_bytes()).unwrap();
        write_v2_trust(&v2_signer, &v2_root);

        // All-or-nothing: reports only the untrusted root while still migrating v2_root.
        let err = ensure_dir_tree_trusted_in(
            &cfg,
            &[v3_root.clone(), v2_root.clone(), untrusted_root.clone()],
        )
        .unwrap_err();
        let nt = err.downcast_ref::<NotTrusted>().unwrap();
        assert_eq!(
            nt.untrusted_directories,
            vec![untrusted_root.to_string_lossy().to_string()]
        );
        assert!(is_dir_trusted(&v3_key, &v2_root).unwrap());

        // Once untrusted_root is trusted, the full tree passes.
        trust_dir(&v3_key, &untrusted_root).unwrap();
        ensure_dir_tree_trusted_in(&cfg, &[v3_root, v2_root, untrusted_root]).unwrap();
    }

    #[test]
    fn test_v3_fingerprint_does_not_expose_raw_key_bytes() {
        let key = TrustKey::from_bytes([0xab; KEY_LEN]);
        assert_ne!(key.fingerprint(), "abababab");
        assert_eq!(key.fingerprint().len(), 8);
    }
}
