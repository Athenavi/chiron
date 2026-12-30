//! Windows DPAPI-backed bearer-token persistence for remote desktop sessions.

use std::path::Path;

use chiron_client::{ClientError, TokenPersistence};
use chiron_platform::secret::{DpapiSecretStore, SecretStore};

/// DPAPI-backed token persistence keyed by the remote server base URL.
pub(crate) struct DpapiTokenPersistence {
    store: DpapiSecretStore,
    key: String,
}

impl DpapiTokenPersistence {
    pub(crate) fn new(data_dir: &Path, base_url: &str) -> Self {
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        for byte in base_url.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        Self {
            store: DpapiSecretStore::new(data_dir),
            key: format!("chiron-remote-session-{hash:016x}"),
        }
    }
}

fn platform_error(error: chiron_platform::PlatformError) -> ClientError {
    ClientError::Config(format!("session token storage failed: {error}"))
}

impl TokenPersistence for DpapiTokenPersistence {
    fn load(&self) -> Result<Option<String>, ClientError> {
        let Some(bytes) = self.store.load(&self.key).map_err(platform_error)? else {
            return Ok(None);
        };
        String::from_utf8(bytes).map(Some).map_err(|_| {
            ClientError::InvalidResponse("persisted session token is not valid UTF-8".to_owned())
        })
    }

    fn save(&self, token: &str) -> Result<(), ClientError> {
        self.store
            .store(&self.key, token.as_bytes())
            .map_err(platform_error)
    }

    fn clear(&self) -> Result<(), ClientError> {
        self.store.delete(&self.key).map_err(platform_error)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_persistence_is_scoped_by_server_url() {
        let dir = tempfile::tempdir().expect("tempdir");
        let first = DpapiTokenPersistence::new(dir.path(), "https://one.example.test");
        let second = DpapiTokenPersistence::new(dir.path(), "https://two.example.test");
        assert_ne!(first.key, second.key);
        first.save("token-one").expect("save");
        assert_eq!(first.load().expect("load").as_deref(), Some("token-one"));
        assert_eq!(second.load().expect("load other"), None);
        first.clear().expect("clear");
        assert_eq!(first.load().expect("load after clear"), None);
    }
}
