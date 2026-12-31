use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustls::crypto::aws_lc_rs::{default_provider, sign::any_eddsa_type};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use rustls::sign::{CertifiedKey, SigningKey};

use crate::Result;
use crate::id::{Id, Key};

/// What comes before an Ed25519 key in its standard form (RFC 8410).
const SPKI: [u8; 12] = [0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00];
/// The same for the private one, which is 32 random bytes.
const PKCS8: [u8; 16] = [
    0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20,
];

/// The pair of keys that says who a machine is.
pub struct Identity {
    pub key: Key,
    pub(crate) certified: Arc<CertifiedKey>,
}

impl Identity {
    /// Reads the key of this machine, or makes it the first time.
    pub fn open(home: &Path) -> Result<Self> {
        fs::create_dir_all(home)?;
        let path = home.join("key");
        let seed = match fs::read(&path) {
            Ok(seed) => seed.try_into().map_err(|_| format!("{} is damaged", path.display()))?,
            Err(error) if error.kind() == ErrorKind::NotFound => create(&path)?,
            Err(error) => return Err(format!("cannot read {}: {error}", path.display()).into()),
        };
        Self::from_seed(&seed)
    }

    fn from_seed(seed: &[u8; 32]) -> Result<Self> {
        let private = PrivatePkcs8KeyDer::from([PKCS8.as_slice(), seed].concat());
        let signer: Arc<dyn SigningKey> = any_eddsa_type(&private)?;
        let public = signer.public_key().ok_or("the key has no public half")?.to_vec();
        let key = key_of(&public).ok_or("the key is not Ed25519")?;
        let certified = CertifiedKey::new(vec![CertificateDer::from(public)], signer);
        Ok(Self { key, certified: Arc::new(certified) })
    }
}

/// The key inside a standard Ed25519 public key, and nothing else.
pub(crate) fn key_of(public: &[u8]) -> Option<Key> {
    Some(Id(public.strip_prefix(&SPKI)?.try_into().ok()?))
}

fn create(path: &Path) -> Result<[u8; 32]> {
    let mut seed = [0; 32];
    default_provider()
        .secure_random
        .fill(&mut seed)
        .map_err(|_| "the system gave no randomness")?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    file.write_all(&seed)?;
    file.sync_all()?;
    Ok(seed)
}

/// Where Sobras keeps its key and its files, or `SOBRAS_HOME`.
pub fn home() -> Result<PathBuf> {
    if let Some(home) = std::env::var_os("SOBRAS_HOME") {
        return Ok(home.into());
    }
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| Some(std::env::home_dir()?.join(".local/share")))
    };
    Ok(base.ok_or("there is no home folder: set SOBRAS_HOME")?.join("sobras"))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A folder of its own for each test, removed with it.
    pub struct Folder(pub PathBuf);

    impl Folder {
        pub fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let number = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let name = format!("sobras-test-{}-{number}", std::process::id());
            let path = std::env::temp_dir().join(name);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_machine_keeps_its_key() {
        let folder = Folder::new();
        let first = Identity::open(&folder.0).unwrap().key;
        assert_eq!(Identity::open(&folder.0).unwrap().key, first);
        assert_ne!(Identity::open(&Folder::new().0).unwrap().key, first);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(folder.0.join("key")).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn the_public_key_is_the_one_of_the_standard() {
        // RFC 8032, section 7.1, test 1.
        let seed = "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60";
        let public = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
        let identity = Identity::from_seed(&seed.parse::<Key>().unwrap().0).unwrap();
        assert_eq!(identity.key.to_string(), public);
    }

    #[test]
    fn a_damaged_key_is_not_replaced() {
        let folder = Folder::new();
        fs::write(folder.0.join("key"), b"short").unwrap();
        assert!(Identity::open(&folder.0).is_err());
        assert_eq!(fs::read(folder.0.join("key")).unwrap(), b"short");
    }
}
