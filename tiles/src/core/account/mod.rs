pub mod atproto;
pub mod authz;
pub mod local;
use std::str::FromStr;

#[cfg(any(debug_assertions, test))]
use std::{io::Write, path::Path};

use anyhow::Result;
use chacha20poly1305::aead::{OsRng, rand_core::RngCore};
use dialog_credentials::{
    Ed25519Signer, Ed25519Verifier, KeyExport,
    native::{SigningKey, VerifyingKey},
};
use dialog_varsig::Principal;
use iroh::SecretKey;
use keyring_core::Entry;
use log::info;

#[cfg(all(debug_assertions, not(test)))]
use crate::utils::config::{ConfigProvider, DefaultProvider};

type Did = String;
type Identity = Did;

fn keyring_entry(app: &str, key: &str) -> Result<Entry> {
    ensure_keyring_store()?;
    Ok(Entry::new(app, key)?)
}

#[cfg(test)]
fn ensure_keyring_store() -> Result<()> {
    // Replacing the process-wide store would discard credentials used by parallel tests.
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        keyring_core::set_default_store(keyring_core::sample::Store::new().unwrap());
    });
    Ok(())
}

#[cfg(not(test))]
fn ensure_keyring_store() -> Result<()> {
    if keyring_core::get_default_store().is_some() {
        return Ok(());
    }

    #[cfg(target_os = "linux")]
    {
        keyring_core::set_default_store(dbus_secret_service_keyring_store::Store::new()?);
        Ok(())
    }

    #[cfg(target_os = "macos")]
    {
        keyring_core::set_default_store(apple_native_keyring_store::keychain::Store::new()?);
        Ok(())
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    anyhow::bail!("secure storage is not supported on this platform");
}

/// Creates an `Identity` for given application
/// The keypair generated will be stored in a file in development builds and
/// in OS secure storage in release builds.
///
/// # Arguments
///
/// - `app`: The service for which Identity is made (for ex: tiles)
pub async fn create_identity(app: &str) -> Result<Identity> {
    #[cfg(all(debug_assertions, not(test)))]
    let _ = app;

    let mut csprng = OsRng;
    let signing_key = SigningKey::generate(&mut csprng);
    let key_material = KeyExport::from(&signing_key.to_bytes());

    let signer = Ed25519Signer::import(key_material).await?;
    let did = signer.ed25519_did().did().to_string();
    info!("secure did {}", &did);

    #[cfg(all(debug_assertions, not(test)))]
    write_secret_to_fs(signing_key.to_keypair_bytes())?;

    #[cfg(any(not(debug_assertions), test))]
    keyring_entry(app, &did)?.set_secret(&signing_key.to_keypair_bytes())?;

    Ok(did)
}

#[cfg(all(debug_assertions, not(test)))]
fn write_secret_to_fs(key_pair: [u8; 64]) -> Result<()> {
    let config_dir = DefaultProvider.get_config_dir()?;
    write_secret_to_dir(&config_dir, key_pair)
}

#[cfg(any(debug_assertions, test))]
fn write_secret_to_dir(config_dir: &Path, key_pair: [u8; 64]) -> Result<()> {
    std::fs::create_dir_all(config_dir)?;
    let file_path = config_dir.join(".dev_secret_key");
    let mut file = tempfile::NamedTempFile::new_in(config_dir)?;
    file.write_all(&key_pair)?;
    file.as_file().sync_all()?;
    file.persist(file_path)?;
    Ok(())
}

#[cfg(all(debug_assertions, not(test)))]
fn read_secret_from_fs() -> Result<Vec<u8>> {
    let config_dir = DefaultProvider.get_config_dir()?;
    read_secret_from_dir(&config_dir)
}

#[cfg(any(debug_assertions, test))]
fn read_secret_from_dir(config_dir: &Path) -> Result<Vec<u8>> {
    Ok(std::fs::read(config_dir.join(".dev_secret_key"))?)
}

/// Returns the `SecretKey` (ed25519_dalek type, but Private Key)
///
/// # Arguments
///
/// - `app`- The service for which Identity is made (for ex: tiles)
/// - `did` - The `Identity` of the service
pub fn get_secret_key(app: &str, did: &str) -> Result<SecretKey> {
    let signing_key = get_signing_key(app, did)?;
    Ok(SecretKey::from_bytes(&signing_key.to_bytes()))
}

fn read_signing_key_from_keyring(app: &str, did: &str) -> Result<SigningKey> {
    let entry = keyring_entry(app, did)?;
    let secret_pair = entry.get_secret()?;
    let bytes: [u8; 64] = secret_pair
        .as_slice()
        .try_into()
        .map_err(|_| anyhow::anyhow!("Invalid keypair length in keyring: expected 64 bytes"))?;
    Ok(SigningKey::from_keypair_bytes(&bytes)?)
}

/// Returns the `SigningKey` (ed25519_dalek SigningKey)
///
/// # Arguments
///
/// - `app`- The service for which Identity is made (for ex: tiles)
/// - `did` - The `Identity` of the service
pub fn get_signing_key(app: &str, did: &str) -> Result<SigningKey> {
    info!("secure did {}", &did);

    #[cfg(all(debug_assertions, not(test)))]
    {
        match read_secret_from_fs() {
            Ok(secret) => {
                let bytes: [u8; 64] = secret.as_slice().try_into().map_err(|_| {
                    anyhow::anyhow!("Invalid keypair length in development file: expected 64 bytes")
                })?;
                let signing_key = SigningKey::from_keypair_bytes(&bytes)?;
                if get_did_from_public_key(&signing_key.verifying_key().to_bytes())? == did {
                    return Ok(signing_key);
                }
            }
            Err(err)
                if err
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|err| err.kind() == std::io::ErrorKind::NotFound) => {}
            Err(err) => return Err(err),
        }
    }

    let signing_key = read_signing_key_from_keyring(app, did)?;
    #[cfg(all(debug_assertions, not(test)))]
    if let Err(err) = write_secret_to_fs(signing_key.to_keypair_bytes()) {
        log::warn!("Failed to migrate signing key to development file: {err}");
    }
    Ok(signing_key)
}
pub fn create_and_save_passkey(app: &str, key: &str) -> Result<String> {
    let rand_bytes = get_random_bytes_32()?;
    let rand_hex: String = rand_bytes.iter().map(|b| format!("{:02x}", b)).collect();
    let entry = keyring_entry(app, key)?;
    entry.set_secret(rand_bytes.as_slice())?;
    Ok(rand_hex)
}

pub fn get_passkey(app: &str, key: &str) -> Result<String> {
    let entry = keyring_entry(app, key)?;
    let secret = entry.get_secret()?;
    Ok(to_hex(secret.as_slice()))
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

pub fn get_public_key_from_did(did: &str) -> Result<[u8; 32]> {
    let verifier = Ed25519Verifier::from_str(did)?;

    Ok(verifier.0.to_bytes())
}

pub fn get_did_from_public_key(publick_key: &[u8; 32]) -> Result<String> {
    let verifying_key = VerifyingKey::from_bytes(publick_key)?;

    let verifier = Ed25519Verifier::from(verifying_key);
    Ok(verifier.to_string())
}

pub fn get_random_bytes() -> [u8; 16] {
    let mut value = [0u8; 16];
    OsRng.fill_bytes(&mut value);
    value
}

pub fn get_random_bytes_32() -> Result<[u8; 32]> {
    let mut value = [0u8; 32];
    OsRng.try_fill_bytes(&mut value)?;
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_create_success() -> Result<()> {
        let did = create_identity("tiles").await?;
        assert!(did.starts_with("did:key"));
        Ok(())
    }

    #[test]
    fn test_roundtrip_public_key_did_conversion() {
        let did = "did:key:z6MkqkPYU3eUSs7Pg4NsSTNbm9hKZ4MU997wKFbBwt9gD5k5";

        let pub_key = get_public_key_from_did(did).unwrap();

        assert_eq!(get_did_from_public_key(&pub_key).unwrap(), did);
    }

    #[test]
    fn test_invalid_plc_roundtrip_public_key_did_conversion() {
        let did = "did:plc:mbk6wgmxiatotzy5b3q57naw";

        assert!(get_public_key_from_did(did).is_err());
    }

    #[test]
    fn test_corrupt_keyring_secret_returns_error() -> Result<()> {
        let entry = keyring_entry("tiles_corrupt_test", "did:key:corrupt")?;
        entry.set_secret(&[1u8; 16])?;

        assert!(get_secret_key("tiles_corrupt_test", "did:key:corrupt").is_err());
        assert!(get_signing_key("tiles_corrupt_test", "did:key:corrupt").is_err());
        Ok(())
    }

    #[test]
    fn test_write_secret_to_dir_preserves_binary_keypair() -> Result<()> {
        let config_root = tempfile::tempdir()?;
        let config_dir = config_root.path().join("tiles");
        let mut key_pair = [0xff; 64];
        key_pair[62..].copy_from_slice(b"\r\n");

        write_secret_to_dir(&config_dir, key_pair)?;

        assert_eq!(std::fs::read(config_dir.join(".dev_secret_key"))?, key_pair);
        Ok(())
    }

    #[test]
    fn test_read_secret_from_dir_preserves_binary_keypair() -> Result<()> {
        let config_dir = tempfile::tempdir()?;
        let mut key_pair = [0xff; 64];
        key_pair[62..].copy_from_slice(b"\r\n");
        std::fs::write(config_dir.path().join(".dev_secret_key"), key_pair)?;

        assert_eq!(read_secret_from_dir(config_dir.path())?, key_pair);
        Ok(())
    }
}
