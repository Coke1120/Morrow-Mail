#![forbid(unsafe_code)]

//! Cross-platform Master Key AEAD vault (`MMV1`) and single-pass legacy macOS
//! Keychain migration engine.
//!
//! All OS Keychain operations are abstracted behind [`VaultKeyBackend`] so unit
//! tests verify fail-closed behavior, caching, and migration invariants with
//! zero real Keychain access.

use crate::{
    create_safe_dir_all, decode_utf8_record, read_regular_file_bounded, validate_dir_shape,
    validate_service, verify_safe_dir_metadata, verify_safe_existing_dir,
    verify_safe_target_for_write_or_delete, write_atomic_secret_file, FileSecretStore, SealCodec,
    SecretKey, SecretStore, StoreError, StoreErrorKind, VaultRecord, MAX_CIPHERTEXT_BYTES,
    MAX_SECRET_BYTES,
};
use aes_gcm::{
    aead::{Aead, KeyInit, Payload},
    Aes256Gcm, Nonce,
};
use std::{
    collections::HashSet,
    fmt, fs, io,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};
use zeroize::Zeroizing;

pub const MACOS_MASTER_KEY_SERVICE: &str = "morrow-mail-vault";
pub const MACOS_MASTER_KEY_ACCOUNT: &str = "master-key-v1";
pub const LEGACY_MIGRATION_MARKER_FILE: &str = ".legacy-keychain-migration-v1.json";

const MASTER_KEY_BYTES: usize = 32;
const MASTER_KEY_PREFIX: &[u8] = b"mmk1:";
const MASTER_KEY_ENCODED_LEN: usize = MASTER_KEY_PREFIX.len() + MASTER_KEY_BYTES * 2;
const MMV1_MAGIC: &[u8; 4] = b"MMV1";
const MMV1_NONCE_BYTES: usize = 12;
const MMV1_TAG_BYTES: usize = 16;
const MMV1_MIN_CIPHERTEXT_BYTES: usize = MMV1_MAGIC.len() + MMV1_NONCE_BYTES + MMV1_TAG_BYTES;
const MMV1_AAD_PREFIX: &[u8] = b"morrow-secrets-store:mmv1\0";
const MAX_MIGRATION_STATE_BYTES: usize = 64 * 1024;

/// Abstract OS backend for vault Master Key custody and read-only legacy item access.
pub trait VaultKeyBackend {
    fn get_master_key(&self) -> Result<Option<Zeroizing<Vec<u8>>>, StoreError>;
    fn add_master_key_if_absent(&self, encoded: &[u8]) -> Result<bool, StoreError>;
    fn list_legacy_accounts(&self, legacy_service: &str) -> Result<Vec<String>, StoreError>;
    fn get_legacy_secret(
        &self,
        legacy_service: &str,
        account: &str,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, StoreError>;
}

/// Native macOS Keychain backend using `Security.framework` FFI via `os_ffi`.
///
/// Only performs `SecItemCopyMatching` and `SecItemAdd` on the dedicated
/// [`MACOS_MASTER_KEY_SERVICE`] item, and read-only `SecItemCopyMatching`
/// queries on legacy items during one-time migration. Never updates or deletes
/// Keychain items.
#[cfg(target_os = "macos")]
#[derive(Debug, Default, Clone, Copy)]
pub struct OsKeychainVaultBackend;

#[cfg(target_os = "macos")]
impl VaultKeyBackend for OsKeychainVaultBackend {
    fn get_master_key(&self) -> Result<Option<Zeroizing<Vec<u8>>>, StoreError> {
        crate::os_ffi::keychain_get(MACOS_MASTER_KEY_SERVICE, MACOS_MASTER_KEY_ACCOUNT)
    }

    fn add_master_key_if_absent(&self, encoded: &[u8]) -> Result<bool, StoreError> {
        crate::os_ffi::keychain_add_if_absent(
            MACOS_MASTER_KEY_SERVICE,
            MACOS_MASTER_KEY_ACCOUNT,
            encoded,
        )
    }

    fn list_legacy_accounts(&self, legacy_service: &str) -> Result<Vec<String>, StoreError> {
        crate::os_ffi::keychain_list_accounts(legacy_service)
    }

    fn get_legacy_secret(
        &self,
        legacy_service: &str,
        account: &str,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, StoreError> {
        crate::os_ffi::keychain_get(legacy_service, account)
    }
}

#[cfg(target_os = "macos")]
pub type MacKeychainVaultStore = MasterKeyVaultStore<OsKeychainVaultBackend>;

#[derive(Default)]
struct VaultRuntimeState {
    master_key: Option<Zeroizing<[u8; MASTER_KEY_BYTES]>>,
    migration_completed: bool,
    legacy_batch_paused: bool,
}

impl fmt::Debug for VaultRuntimeState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

/// Single-master-key AES-256-GCM credential vault built atop [`FileSecretStore`].
pub struct MasterKeyVaultStore<B> {
    dir: PathBuf,
    service: String,
    backend: B,
    state: Arc<RwLock<VaultRuntimeState>>,
}

impl<B: Clone> Clone for MasterKeyVaultStore<B> {
    fn clone(&self) -> Self {
        Self {
            dir: self.dir.clone(),
            service: self.service.clone(),
            backend: self.backend.clone(),
            state: Arc::clone(&self.state),
        }
    }
}

impl<B> fmt::Debug for MasterKeyVaultStore<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

impl<B: Default> MasterKeyVaultStore<B> {
    /// Lazily configures a vault bound to `dir` and `service`.
    /// Performs zero Keychain calls and creates zero directories until used.
    pub fn new(dir: impl AsRef<Path>, service: impl Into<String>) -> Self {
        Self::with_backend(dir, service, B::default())
    }
}

impl<B> MasterKeyVaultStore<B> {
    /// Lazily configures a vault with an explicit [`VaultKeyBackend`].
    /// Performs zero Keychain calls and creates zero directories until used.
    pub fn with_backend(dir: impl AsRef<Path>, service: impl Into<String>, backend: B) -> Self {
        Self {
            dir: dir.as_ref().to_path_buf(),
            service: service.into(),
            backend,
            state: Arc::new(RwLock::new(VaultRuntimeState::default())),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }
}

impl<B: VaultKeyBackend> MasterKeyVaultStore<B> {
    fn validate_store_context(&self) -> Result<bool, StoreError> {
        validate_service(&self.service)?;
        validate_dir_shape(&self.dir)?;
        match fs::symlink_metadata(&self.dir) {
            Ok(meta) => {
                verify_safe_dir_metadata(&meta)?;
                Ok(true)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(_) => Err(StoreError::new(
                StoreErrorKind::UnsafePath,
                "Secret store directory metadata unavailable",
            )),
        }
    }

    fn has_existing_vault_records(&self) -> Result<bool, StoreError> {
        match fs::symlink_metadata(&self.dir) {
            Ok(meta) => verify_safe_dir_metadata(&meta)?,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(_) => {
                return Err(StoreError::new(
                    StoreErrorKind::UnsafePath,
                    "Secret store directory metadata unavailable",
                ));
            }
        }
        let entries = fs::read_dir(&self.dir).map_err(|_| {
            StoreError::new(StoreErrorKind::Io, "Unable to inspect secret store entries")
        })?;
        for entry in entries {
            let entry = entry.map_err(|_| {
                StoreError::new(StoreErrorKind::Io, "Unable to read secret store entry")
            })?;
            if entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("v2-"))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn v2_file_exists(&self, key: &SecretKey) -> Result<bool, StoreError> {
        match fs::symlink_metadata(&self.dir) {
            Ok(meta) => verify_safe_dir_metadata(&meta)?,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(_) => {
                return Err(StoreError::new(
                    StoreErrorKind::UnsafePath,
                    "Secret store directory metadata unavailable",
                ));
            }
        }
        let dest = self.dir.join(key.dpapi_filename_for(&self.service));
        verify_safe_target_for_write_or_delete(&dest)
    }

    fn read_v2_ciphertext_locked(&self, key: &SecretKey) -> Result<Option<Vec<u8>>, StoreError> {
        validate_service(&self.service)?;
        verify_safe_existing_dir(&self.dir)?;
        let v2_name = key.dpapi_filename_for(&self.service);
        read_regular_file_bounded(&self.dir, &v2_name, MAX_CIPHERTEXT_BYTES)
    }

    fn decrypt_v2_record(
        &self,
        key: &SecretKey,
        master_key: Zeroizing<[u8; MASTER_KEY_BYTES]>,
        sealed: &[u8],
    ) -> Result<VaultRecord, StoreError> {
        let codec = Mmv1Codec::new(master_key);
        let plaintext = codec.unseal_for(&self.service, key.account(), sealed)?;
        decode_utf8_record(plaintext)
    }

    fn ensure_master_key_for_write(
        &self,
        guard: &mut VaultRuntimeState,
    ) -> Result<Zeroizing<[u8; MASTER_KEY_BYTES]>, StoreError> {
        if let Some(ref key) = guard.master_key {
            return Ok(key.clone());
        }

        if let Some(encoded) = self.backend.get_master_key()? {
            let key = decode_master_key(&encoded)?;
            guard.master_key = Some(key.clone());
            return Ok(key);
        }

        if self.has_existing_vault_records()? {
            return Err(StoreError::new(
                StoreErrorKind::Unavailable,
                "macOS vault master key missing for existing encrypted records",
            ));
        }

        let new_key = generate_master_key()?;
        let encoded = encode_master_key(&new_key);
        let added = self.backend.add_master_key_if_absent(&encoded)?;
        if added {
            guard.master_key = Some(new_key.clone());
            return Ok(new_key);
        }

        let Some(winner_encoded) = self.backend.get_master_key()? else {
            return Err(StoreError::new(
                StoreErrorKind::Unavailable,
                "macOS vault master key unavailable after concurrent creation",
            ));
        };
        let winner = decode_master_key(&winner_encoded)?;
        guard.master_key = Some(winner.clone());
        Ok(winner)
    }

    fn ensure_master_key_read_only(
        &self,
        guard: &mut VaultRuntimeState,
    ) -> Result<Option<Zeroizing<[u8; MASTER_KEY_BYTES]>>, StoreError> {
        if let Some(ref key) = guard.master_key {
            return Ok(Some(key.clone()));
        }
        if !self.has_existing_vault_records()? {
            return Ok(None);
        }
        let Some(encoded) = self.backend.get_master_key()? else {
            return Err(StoreError::new(
                StoreErrorKind::Unavailable,
                "macOS vault master key missing for existing encrypted records",
            ));
        };
        let key = decode_master_key(&encoded)?;
        guard.master_key = Some(key.clone());
        Ok(Some(key))
    }

    fn persist_migration_state(
        &self,
        guard: &mut VaultRuntimeState,
        mig: &MigrationState,
    ) -> Result<(), StoreError> {
        create_safe_dir_all(&self.dir)?;
        let json = mig.to_json_bytes()?;
        write_atomic_secret_file(&self.dir, LEGACY_MIGRATION_MARKER_FILE, &json)?;
        if mig.completed {
            guard.migration_completed = true;
            guard.legacy_batch_paused = false;
        }
        Ok(())
    }

    fn load_or_discover_migration_state(
        &self,
        guard: &mut VaultRuntimeState,
        dir_exists: bool,
    ) -> Result<Option<MigrationState>, StoreError> {
        if guard.migration_completed {
            return Ok(None);
        }

        if dir_exists {
            if let Some(bytes) = read_regular_file_bounded(
                &self.dir,
                LEGACY_MIGRATION_MARKER_FILE,
                MAX_MIGRATION_STATE_BYTES,
            )? {
                let mig = MigrationState::from_json_bytes(&bytes)?;
                if mig.completed {
                    guard.migration_completed = true;
                    return Ok(None);
                }
                return Ok(Some(mig));
            }
        }

        let raw_accounts = self.backend.list_legacy_accounts(&self.service)?;
        let mut seen = HashSet::with_capacity(raw_accounts.len());
        let mut pending = Vec::with_capacity(raw_accounts.len());
        for acct in raw_accounts {
            if !acct.contains('\0') && seen.insert(acct.clone()) {
                pending.push(acct);
            }
        }

        if pending.is_empty() {
            let done = MigrationState {
                version: 1,
                completed: true,
                pending: Vec::new(),
            };
            self.persist_migration_state(guard, &done)?;
            return Ok(None);
        }

        Ok(Some(MigrationState {
            version: 1,
            completed: false,
            pending,
        }))
    }

    fn drain_pending_for_get(
        &self,
        guard: &mut VaultRuntimeState,
        mig: &mut MigrationState,
        target_key: &SecretKey,
    ) -> Result<(), StoreError> {
        let master_key = self.ensure_master_key_for_write(guard)?;
        create_safe_dir_all(&self.dir)?;
        let file_store = FileSecretStore::open_existing_strict(
            &self.dir,
            &self.service,
            Mmv1Codec::new(master_key),
        )?;

        let mut next_pending = Vec::with_capacity(mig.pending.len());
        let mut aborted: Option<(String, StoreError)> = None;

        for (idx, acct) in mig.pending.iter().enumerate() {
            let Ok(k) = SecretKey::new(acct.clone()) else {
                continue;
            };
            let v2_name = k.dpapi_filename_for(&self.service);
            if verify_safe_target_for_write_or_delete(&self.dir.join(&v2_name))? {
                // Local v2 record takes precedence over legacy Keychain item.
                continue;
            }

            match self.backend.get_legacy_secret(&self.service, acct) {
                Ok(Some(bytes)) => match decode_utf8_record(bytes) {
                    Ok(record) => file_store.set(&k, &record)?,
                    Err(err) => {
                        if acct == target_key.account() {
                            next_pending.extend(mig.pending[idx..].iter().cloned());
                            mig.pending = next_pending;
                            mig.completed = false;
                            self.persist_migration_state(guard, mig)?;
                            return Err(err);
                        }
                        // Skip non-target corrupt/oversized legacy noise so normal accounts proceed.
                        continue;
                    }
                },
                Ok(None) => continue,
                Err(err) => {
                    guard.legacy_batch_paused = true;
                    next_pending.extend(mig.pending[idx..].iter().cloned());
                    aborted = Some((acct.clone(), err));
                    break;
                }
            }
        }

        if let Some((failed_acct, err)) = aborted {
            guard.legacy_batch_paused = true;
            mig.pending = next_pending;
            mig.completed = false;
            self.persist_migration_state(guard, mig)?;
            if self.v2_file_exists(target_key)? {
                return Ok(());
            }
            if target_key.account() == failed_acct
                || mig.pending.iter().any(|p| p == target_key.account())
            {
                return Err(err);
            }
            return Ok(());
        }

        mig.pending.clear();
        mig.completed = true;
        self.persist_migration_state(guard, mig)?;
        Ok(())
    }

    fn migrate_single_pending_for_get(
        &self,
        guard: &mut VaultRuntimeState,
        mig: &mut MigrationState,
        target_key: &SecretKey,
    ) -> Result<(), StoreError> {
        if !mig.pending.iter().any(|acct| acct == target_key.account()) {
            return Ok(());
        }

        if self.v2_file_exists(target_key)? {
            mig.pending.retain(|acct| acct != target_key.account());
            mig.completed = mig.pending.is_empty();
            return self.persist_migration_state(guard, mig);
        }

        let master_key = self.ensure_master_key_for_write(guard)?;
        create_safe_dir_all(&self.dir)?;
        let file_store = FileSecretStore::open_existing_strict(
            &self.dir,
            &self.service,
            Mmv1Codec::new(master_key),
        )?;

        if let Some(bytes) = self
            .backend
            .get_legacy_secret(&self.service, target_key.account())?
        {
            let record = decode_utf8_record(bytes)?;
            file_store.set(target_key, &record)?;
        }

        mig.pending.retain(|acct| acct != target_key.account());
        mig.completed = mig.pending.is_empty();
        self.persist_migration_state(guard, mig)
    }

    fn drain_pending_after_set(
        &self,
        guard: &mut VaultRuntimeState,
        mig: &mut MigrationState,
        master_key: Zeroizing<[u8; MASTER_KEY_BYTES]>,
    ) -> Result<(), StoreError> {
        if mig.pending.is_empty() {
            mig.completed = true;
            return self.persist_migration_state(guard, mig);
        }

        let file_store = FileSecretStore::open_existing_strict(
            &self.dir,
            &self.service,
            Mmv1Codec::new(master_key),
        )?;
        let mut next_pending = Vec::with_capacity(mig.pending.len());
        let mut aborted = false;

        for (idx, acct) in mig.pending.iter().enumerate() {
            let Ok(k) = SecretKey::new(acct.clone()) else {
                continue;
            };
            let v2_name = k.dpapi_filename_for(&self.service);
            if verify_safe_target_for_write_or_delete(&self.dir.join(&v2_name))? {
                continue;
            }
            match self.backend.get_legacy_secret(&self.service, acct) {
                Ok(Some(bytes)) => {
                    if let Ok(record) = decode_utf8_record(bytes) {
                        file_store.set(&k, &record)?;
                    }
                }
                Ok(None) => continue,
                Err(_) => {
                    guard.legacy_batch_paused = true;
                    next_pending.extend(mig.pending[idx..].iter().cloned());
                    aborted = true;
                    break;
                }
            }
        }

        if aborted {
            mig.pending = next_pending;
            mig.completed = false;
        } else {
            mig.pending.clear();
            mig.completed = true;
        }
        self.persist_migration_state(guard, mig)
    }
}

impl<B: VaultKeyBackend> SecretStore for MasterKeyVaultStore<B> {
    fn service(&self) -> &str {
        &self.service
    }

    fn get(&self, key: &SecretKey) -> Result<Option<VaultRecord>, StoreError> {
        // Steady-state fast path: hold shared read lock during file open+read so
        // concurrent readers run in parallel while excluding concurrent `set()`/`delete()`
        // writes from unlinking/renaming between `openat` and `fstat`. Release the read
        // lock before CPU-bound AEAD decryption.
        let read_guard = self.state.read().map_err(|_| {
            StoreError::new(StoreErrorKind::Unavailable, "Vault runtime lock poisoned")
        })?;
        if read_guard.migration_completed {
            if let Some(ref key_bytes) = read_guard.master_key {
                let master_key = key_bytes.clone();
                let sealed = self.read_v2_ciphertext_locked(key)?;
                drop(read_guard);
                return match sealed {
                    Some(bytes) => self.decrypt_v2_record(key, master_key, &bytes).map(Some),
                    None => Ok(None),
                };
            }
        }
        drop(read_guard);

        // Cold-start / uncached path: acquire exclusive write lock, re-check state,
        // and complete file open+read under the lock before releasing for AEAD decryption.
        let (master_key, sealed) = {
            let mut guard = self.state.write().map_err(|_| {
                StoreError::new(StoreErrorKind::Unavailable, "Vault runtime lock poisoned")
            })?;

            let master_key = if guard.migration_completed {
                if let Some(ref key_bytes) = guard.master_key {
                    key_bytes.clone()
                } else {
                    let dir_exists = self.validate_store_context()?;
                    if dir_exists {
                        let dest = self.dir.join(key.dpapi_filename_for(&self.service));
                        let _ = verify_safe_target_for_write_or_delete(&dest)?;
                    }
                    let Some(key_bytes) = self.ensure_master_key_read_only(&mut guard)? else {
                        return Ok(None);
                    };
                    key_bytes
                }
            } else {
                let dir_exists = self.validate_store_context()?;

                if let Some(mut mig) =
                    self.load_or_discover_migration_state(&mut guard, dir_exists)?
                {
                    if guard.legacy_batch_paused {
                        self.migrate_single_pending_for_get(&mut guard, &mut mig, key)?;
                    } else {
                        self.drain_pending_for_get(&mut guard, &mut mig, key)?;
                    }
                }

                // Check target path safety early (rejects symlinks even before Master Key lookup).
                let dest = self.dir.join(key.dpapi_filename_for(&self.service));
                let _ = verify_safe_target_for_write_or_delete(&dest)?;
                let Some(key_bytes) = self.ensure_master_key_read_only(&mut guard)? else {
                    return Ok(None);
                };
                key_bytes
            };

            let sealed = self.read_v2_ciphertext_locked(key)?;
            (master_key, sealed)
        };

        match sealed {
            Some(bytes) => self.decrypt_v2_record(key, master_key, &bytes).map(Some),
            None => Ok(None),
        }
    }

    fn set(&self, key: &SecretKey, record: &VaultRecord) -> Result<(), StoreError> {
        let bytes = record.as_storage().as_bytes();
        if bytes.len() > MAX_SECRET_BYTES {
            return Err(StoreError::new(
                StoreErrorKind::SecretTooLarge,
                "Credential record exceeds maximum allowed size",
            ));
        }

        let mut guard = self.state.write().map_err(|_| {
            StoreError::new(StoreErrorKind::Unavailable, "Vault runtime lock poisoned")
        })?;
        let dir_exists = self.validate_store_context()?;

        let master_key = self.ensure_master_key_for_write(&mut guard)?;
        let mig_opt = self.load_or_discover_migration_state(&mut guard, dir_exists)?;

        let file_store = FileSecretStore::open_or_create_strict(
            &self.dir,
            &self.service,
            Mmv1Codec::new(master_key.clone()),
        )?;
        file_store.set(key, record)?;

        if let Some(mut mig) = mig_opt {
            mig.pending.retain(|acct| acct != key.account());
            if guard.legacy_batch_paused {
                mig.completed = mig.pending.is_empty();
                self.persist_migration_state(&mut guard, &mig)?;
            } else {
                self.drain_pending_after_set(&mut guard, &mut mig, master_key)?;
            }
        }
        Ok(())
    }

    fn delete(&self, key: &SecretKey) -> Result<bool, StoreError> {
        let mut guard = self.state.write().map_err(|_| {
            StoreError::new(StoreErrorKind::Unavailable, "Vault runtime lock poisoned")
        })?;
        let dir_exists = self.validate_store_context()?;

        let mig_opt = self.load_or_discover_migration_state(&mut guard, dir_exists)?;
        let had_v2 = self.v2_file_exists(key)?;

        if had_v2 || self.has_existing_vault_records()? {
            let _ = self.ensure_master_key_read_only(&mut guard)?;
        }

        if had_v2 {
            let dest = self.dir.join(key.dpapi_filename_for(&self.service));
            fs::remove_file(&dest).map_err(|_| {
                StoreError::new(StoreErrorKind::Io, "Unable to delete sealed secret file")
            })?;
        }

        if let Some(mut mig) = mig_opt {
            let prev_len = mig.pending.len();
            mig.pending.retain(|acct| acct != key.account());
            let was_pending = mig.pending.len() != prev_len;
            mig.completed = mig.pending.is_empty();
            self.persist_migration_state(&mut guard, &mig)?;
            return Ok(had_v2 || was_pending);
        }

        Ok(had_v2)
    }
}

struct Mmv1Codec {
    key: Zeroizing<[u8; MASTER_KEY_BYTES]>,
}

impl fmt::Debug for Mmv1Codec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Mmv1Codec([redacted])")
    }
}

impl Mmv1Codec {
    fn new(key: Zeroizing<[u8; MASTER_KEY_BYTES]>) -> Self {
        Self { key }
    }
}

impl SealCodec for Mmv1Codec {
    fn seal(&self, _plaintext: &[u8]) -> Result<Zeroizing<Vec<u8>>, StoreError> {
        Err(StoreError::new(
            StoreErrorKind::InvalidKey,
            "Vault codec requires service and account binding",
        ))
    }

    fn unseal(&self, _ciphertext: &[u8]) -> Result<Zeroizing<Vec<u8>>, StoreError> {
        Err(StoreError::new(
            StoreErrorKind::InvalidKey,
            "Vault codec requires service and account binding",
        ))
    }

    fn seal_for(
        &self,
        service: &str,
        account: &str,
        plaintext: &[u8],
    ) -> Result<Zeroizing<Vec<u8>>, StoreError> {
        if plaintext.len() > MAX_SECRET_BYTES {
            return Err(StoreError::new(
                StoreErrorKind::SecretTooLarge,
                "Credential record exceeds maximum allowed size",
            ));
        }

        let mut nonce_bytes = [0u8; MMV1_NONCE_BYTES];
        getrandom::getrandom(&mut nonce_bytes).map_err(|_| {
            StoreError::new(
                StoreErrorKind::Unavailable,
                "System CSPRNG unavailable for nonce",
            )
        })?;
        let aad = build_mmv1_aad(service, account);
        let cipher = Aes256Gcm::new_from_slice(&*self.key).map_err(|_| {
            StoreError::new(StoreErrorKind::CorruptRecord, "Invalid vault master key")
        })?;
        let ct_and_tag = cipher
            .encrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: plaintext,
                    aad: &aad,
                },
            )
            .map_err(|_| {
                StoreError::new(StoreErrorKind::Unavailable, "Vault AEAD encryption failed")
            })?;

        let mut out = Zeroizing::new(Vec::with_capacity(
            MMV1_MAGIC.len() + MMV1_NONCE_BYTES + ct_and_tag.len(),
        ));
        out.extend_from_slice(MMV1_MAGIC);
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ct_and_tag);
        Ok(out)
    }

    fn unseal_for(
        &self,
        service: &str,
        account: &str,
        ciphertext: &[u8],
    ) -> Result<Zeroizing<Vec<u8>>, StoreError> {
        if ciphertext.len() < MMV1_MIN_CIPHERTEXT_BYTES || !ciphertext.starts_with(MMV1_MAGIC) {
            return Err(StoreError::new(
                StoreErrorKind::CorruptRecord,
                "Vault ciphertext header is invalid",
            ));
        }
        let nonce_bytes = &ciphertext[MMV1_MAGIC.len()..MMV1_MAGIC.len() + MMV1_NONCE_BYTES];
        let ct_and_tag = &ciphertext[MMV1_MAGIC.len() + MMV1_NONCE_BYTES..];
        let aad = build_mmv1_aad(service, account);

        let cipher = Aes256Gcm::new_from_slice(&*self.key).map_err(|_| {
            StoreError::new(StoreErrorKind::CorruptRecord, "Invalid vault master key")
        })?;
        let plaintext = cipher
            .decrypt(
                Nonce::from_slice(nonce_bytes),
                Payload {
                    msg: ct_and_tag,
                    aad: &aad,
                },
            )
            .map_err(|_| {
                StoreError::new(
                    StoreErrorKind::CorruptRecord,
                    "Vault ciphertext authentication failed",
                )
            })?;
        Ok(Zeroizing::new(plaintext))
    }
}

fn build_mmv1_aad(service: &str, account: &str) -> Vec<u8> {
    let mut aad = Vec::with_capacity(MMV1_AAD_PREFIX.len() + 16 + service.len() + account.len());
    aad.extend_from_slice(MMV1_AAD_PREFIX);
    aad.extend_from_slice(&(service.len() as u64).to_le_bytes());
    aad.extend_from_slice(service.as_bytes());
    aad.extend_from_slice(&(account.len() as u64).to_le_bytes());
    aad.extend_from_slice(account.as_bytes());
    aad
}

fn generate_master_key() -> Result<Zeroizing<[u8; MASTER_KEY_BYTES]>, StoreError> {
    let mut raw = Zeroizing::new([0u8; MASTER_KEY_BYTES]);
    getrandom::getrandom(&mut *raw).map_err(|_| {
        StoreError::new(
            StoreErrorKind::Unavailable,
            "System CSPRNG unavailable for master key",
        )
    })?;
    Ok(raw)
}

fn encode_master_key(raw: &[u8; MASTER_KEY_BYTES]) -> Zeroizing<Vec<u8>> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = Zeroizing::new(Vec::with_capacity(MASTER_KEY_ENCODED_LEN));
    out.extend_from_slice(MASTER_KEY_PREFIX);
    for &byte in raw {
        out.push(HEX[(byte >> 4) as usize]);
        out.push(HEX[(byte & 0x0f) as usize]);
    }
    out
}

fn decode_master_key(encoded: &[u8]) -> Result<Zeroizing<[u8; MASTER_KEY_BYTES]>, StoreError> {
    if encoded.len() != MASTER_KEY_ENCODED_LEN || !encoded.starts_with(MASTER_KEY_PREFIX) {
        return Err(StoreError::new(
            StoreErrorKind::CorruptRecord,
            "Vault master key encoding is invalid",
        ));
    }
    let hex = &encoded[MASTER_KEY_PREFIX.len()..];
    let mut out = Zeroizing::new([0u8; MASTER_KEY_BYTES]);
    for (idx, dst) in out.iter_mut().enumerate() {
        let hi = decode_lower_hex_nibble(hex[idx * 2]).ok_or_else(|| {
            StoreError::new(
                StoreErrorKind::CorruptRecord,
                "Vault master key hex payload is invalid",
            )
        })?;
        let lo = decode_lower_hex_nibble(hex[idx * 2 + 1]).ok_or_else(|| {
            StoreError::new(
                StoreErrorKind::CorruptRecord,
                "Vault master key hex payload is invalid",
            )
        })?;
        *dst = (hi << 4) | lo;
    }
    Ok(out)
}

fn decode_lower_hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

#[derive(Debug, PartialEq, Eq)]
struct MigrationState {
    version: u64,
    completed: bool,
    pending: Vec<String>,
}

impl MigrationState {
    fn to_json_bytes(&self) -> Result<Vec<u8>, StoreError> {
        let mut out = String::from("{\"version\":");
        out.push_str(&self.version.to_string());
        out.push_str(",\"completed\":");
        out.push_str(if self.completed { "true" } else { "false" });
        out.push_str(",\"pending\":[");
        for (idx, item) in self.pending.iter().enumerate() {
            if idx > 0 {
                out.push(',');
            }
            push_json_string(&mut out, item);
        }
        out.push_str("]}");
        if out.len() > MAX_MIGRATION_STATE_BYTES {
            return Err(StoreError::new(
                StoreErrorKind::SecretTooLarge,
                "Legacy migration state exceeds maximum size",
            ));
        }
        Ok(out.into_bytes())
    }

    fn from_json_bytes(bytes: &[u8]) -> Result<Self, StoreError> {
        let text = std::str::from_utf8(bytes).map_err(|_| {
            StoreError::new(
                StoreErrorKind::CorruptRecord,
                "Legacy migration state is not valid UTF-8",
            )
        })?;
        let mut cursor = JsonCursor::new(text);
        let state = cursor.parse_migration_state().ok_or_else(|| {
            StoreError::new(
                StoreErrorKind::CorruptRecord,
                "Legacy migration state JSON is corrupt",
            )
        })?;
        if state.version != 1
            || (state.completed && !state.pending.is_empty())
            || state.pending.iter().any(|item| item.contains('\0'))
        {
            return Err(StoreError::new(
                StoreErrorKind::CorruptRecord,
                "Legacy migration state failed invariant checks",
            ));
        }
        Ok(state)
    }
}

fn push_json_string(out: &mut String, s: &str) {
    use std::fmt::Write as _;
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

struct JsonCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonCursor<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while matches!(self.bytes.get(self.pos), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn consume_byte(&mut self, expected: u8) -> bool {
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&expected) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn parse_migration_state(&mut self) -> Option<MigrationState> {
        if !self.consume_byte(b'{') {
            return None;
        }

        let mut version: Option<u64> = None;
        let mut completed: Option<bool> = None;
        let mut pending: Option<Vec<String>> = None;

        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&b'}') {
            return None;
        }

        loop {
            let key = self.parse_string()?;
            if !self.consume_byte(b':') {
                return None;
            }
            match key.as_str() {
                "version" => {
                    if version.is_some() {
                        return None;
                    }
                    version = Some(self.parse_u64()?);
                }
                "completed" => {
                    if completed.is_some() {
                        return None;
                    }
                    completed = Some(self.parse_bool()?);
                }
                "pending" => {
                    if pending.is_some() {
                        return None;
                    }
                    pending = Some(self.parse_string_array()?);
                }
                _ => return None,
            }

            self.skip_ws();
            match self.bytes.get(self.pos) {
                Some(&b',') => self.pos += 1,
                Some(&b'}') => {
                    self.pos += 1;
                    break;
                }
                _ => return None,
            }
        }

        self.skip_ws();
        if self.pos != self.bytes.len() {
            return None;
        }

        Some(MigrationState {
            version: version?,
            completed: completed?,
            pending: pending?,
        })
    }

    fn parse_u64(&mut self) -> Option<u64> {
        self.skip_ws();
        let start = self.pos;
        let first = *self.bytes.get(self.pos)?;
        if first == b'0' {
            self.pos += 1;
            if matches!(
                self.bytes.get(self.pos),
                Some(b'0'..=b'9' | b'.' | b'e' | b'E')
            ) {
                return None;
            }
            return Some(0);
        }
        if !first.is_ascii_digit() {
            return None;
        }
        while matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
        if matches!(self.bytes.get(self.pos), Some(b'.' | b'e' | b'E')) {
            return None;
        }
        std::str::from_utf8(&self.bytes[start..self.pos])
            .ok()?
            .parse::<u64>()
            .ok()
    }

    fn parse_bool(&mut self) -> Option<bool> {
        self.skip_ws();
        if self.bytes[self.pos..].starts_with(b"true") {
            self.pos += 4;
            Some(true)
        } else if self.bytes[self.pos..].starts_with(b"false") {
            self.pos += 5;
            Some(false)
        } else {
            None
        }
    }

    fn parse_string_array(&mut self) -> Option<Vec<String>> {
        if !self.consume_byte(b'[') {
            return None;
        }
        let mut items = Vec::new();
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&b']') {
            self.pos += 1;
            return Some(items);
        }
        loop {
            items.push(self.parse_string()?);
            self.skip_ws();
            match self.bytes.get(self.pos) {
                Some(&b',') => self.pos += 1,
                Some(&b']') => {
                    self.pos += 1;
                    break;
                }
                _ => return None,
            }
        }
        Some(items)
    }

    fn parse_string(&mut self) -> Option<String> {
        if !self.consume_byte(b'"') {
            return None;
        }
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Some(out);
            }
            if b == b'\\' {
                self.pos += 1;
                let esc = *self.bytes.get(self.pos)?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{08}'),
                    b'f' => out.push('\u{0C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.parse_hex4()?;
                        if (0xD800..=0xDBFF).contains(&code) {
                            if !self.bytes[self.pos..].starts_with(b"\\u") {
                                return None;
                            }
                            self.pos += 2;
                            let low = self.parse_hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return None;
                            }
                            let cp =
                                0x10000 + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                            out.push(char::from_u32(cp)?);
                        } else if (0xDC00..=0xDFFF).contains(&code) {
                            return None;
                        } else {
                            out.push(char::from_u32(code as u32)?);
                        }
                    }
                    _ => return None,
                }
                continue;
            }
            if b < 0x20 {
                return None;
            }
            let rest = std::str::from_utf8(&self.bytes[self.pos..]).ok()?;
            let ch = rest.chars().next()?;
            out.push(ch);
            self.pos += ch.len_utf8();
        }
        None
    }

    fn parse_hex4(&mut self) -> Option<u16> {
        let slice = self.bytes.get(self.pos..self.pos + 4)?;
        let text = std::str::from_utf8(slice).ok()?;
        let val = u16::from_str_radix(text, 16).ok()?;
        self.pos += 4;
        Some(val)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SERVICE;
    use std::collections::HashMap;
    use std::sync::Mutex;

    #[derive(Default)]
    struct MockState {
        master_key: Option<Vec<u8>>,
        get_master_key_err: Option<StoreError>,
        add_master_key_err: Option<StoreError>,
        add_master_key_race_winner: Option<Vec<u8>>,
        list_legacy_err: Option<StoreError>,
        legacy_order: Vec<String>,
        legacy_secrets: HashMap<String, Vec<u8>>,
        legacy_errors: HashMap<String, StoreError>,
        get_master_key_calls: usize,
        add_master_key_calls: usize,
        list_legacy_calls: usize,
        get_legacy_calls: Vec<String>,
    }

    #[derive(Clone, Default)]
    struct MockVaultKeyBackend {
        inner: Arc<Mutex<MockState>>,
    }

    impl MockVaultKeyBackend {
        fn with_legacy(entries: Vec<(&str, &str)>) -> Self {
            let mut state = MockState::default();
            for (k, v) in entries {
                state.legacy_order.push(k.to_owned());
                state
                    .legacy_secrets
                    .insert(k.to_owned(), v.as_bytes().to_vec());
            }
            Self {
                inner: Arc::new(Mutex::new(state)),
            }
        }
    }

    impl VaultKeyBackend for MockVaultKeyBackend {
        fn get_master_key(&self) -> Result<Option<Zeroizing<Vec<u8>>>, StoreError> {
            let mut guard = self.inner.lock().unwrap();
            guard.get_master_key_calls += 1;
            if let Some(ref err) = guard.get_master_key_err {
                return Err(err.clone());
            }
            Ok(guard
                .master_key
                .as_ref()
                .map(|bytes| Zeroizing::new(bytes.clone())))
        }

        fn add_master_key_if_absent(&self, encoded: &[u8]) -> Result<bool, StoreError> {
            let mut guard = self.inner.lock().unwrap();
            guard.add_master_key_calls += 1;
            if let Some(ref err) = guard.add_master_key_err {
                return Err(err.clone());
            }
            if let Some(winner) = guard.add_master_key_race_winner.take() {
                guard.master_key = Some(winner);
                return Ok(false);
            }
            if guard.master_key.is_some() {
                return Ok(false);
            }
            guard.master_key = Some(encoded.to_vec());
            Ok(true)
        }

        fn list_legacy_accounts(&self, _legacy_service: &str) -> Result<Vec<String>, StoreError> {
            let mut guard = self.inner.lock().unwrap();
            guard.list_legacy_calls += 1;
            if let Some(ref err) = guard.list_legacy_err {
                return Err(err.clone());
            }
            Ok(guard.legacy_order.clone())
        }

        fn get_legacy_secret(
            &self,
            _legacy_service: &str,
            account: &str,
        ) -> Result<Option<Zeroizing<Vec<u8>>>, StoreError> {
            let mut guard = self.inner.lock().unwrap();
            guard.get_legacy_calls.push(account.to_owned());
            if let Some(err) = guard.legacy_errors.get(account) {
                return Err(err.clone());
            }
            Ok(guard
                .legacy_secrets
                .get(account)
                .map(|bytes| Zeroizing::new(bytes.clone())))
        }
    }

    #[test]
    fn vault_migration_caching_and_no_resurrection() {
        // Fresh install with zero legacy entries: lazy constructor + zero master-key creation.
        let fresh_dir = tempfile::tempdir().unwrap();
        let fresh_secrets_dir = fresh_dir.path().join("secrets");
        let fresh_backend = MockVaultKeyBackend::default();
        let fresh_store =
            MasterKeyVaultStore::with_backend(&fresh_secrets_dir, SERVICE, fresh_backend.clone());
        assert!(!fresh_secrets_dir.exists());
        assert_eq!(fresh_store.service(), SERVICE);
        assert_eq!(format!("{fresh_store:?}"), "[redacted]");
        let missing_key = SecretKey::new("missing".into()).unwrap();
        assert!(fresh_store.get(&missing_key).unwrap().is_none());
        assert!(fresh_store.get(&missing_key).unwrap().is_none());
        {
            let guard = fresh_backend.inner.lock().unwrap();
            assert_eq!(guard.add_master_key_calls, 0);
            assert_eq!(guard.get_master_key_calls, 0);
            assert_eq!(guard.list_legacy_calls, 1);
        }

        // Upgrade migration covering mail, :calendar, ai:api_key, and empty secret.
        let dir = tempfile::tempdir().unwrap();
        let secrets_dir = dir.path().join("secrets");
        let backend = MockVaultKeyBackend::with_legacy(vec![
            (
                "acct-1",
                r#"{"refreshToken":"tok-1","unicode":"鑰匙\"\\end"}"#,
            ),
            ("acct-1:calendar", "cal-token-1"),
            ("ai:api_key", "ai-key-1"),
            ("empty-secret", ""),
        ]);

        let store = MasterKeyVaultStore::with_backend(&secrets_dir, SERVICE, backend.clone());
        let cloned = store.clone();

        let k_mail = SecretKey::new("acct-1".into()).unwrap();
        let k_cal = SecretKey::new("acct-1:calendar".into()).unwrap();
        let k_ai = SecretKey::new("ai:api_key".into()).unwrap();
        let k_empty = SecretKey::new("empty-secret".into()).unwrap();

        assert_eq!(
            store.get(&k_mail).unwrap().unwrap().as_storage(),
            r#"{"refreshToken":"tok-1","unicode":"鑰匙\"\\end"}"#
        );
        assert_eq!(
            cloned.get(&k_cal).unwrap().unwrap().as_storage(),
            "cal-token-1"
        );
        assert_eq!(cloned.get(&k_ai).unwrap().unwrap().as_storage(), "ai-key-1");
        assert_eq!(store.get(&k_empty).unwrap().unwrap().as_storage(), "");

        // Delete calendar token, verify next process never resurrects or calls legacy Keychain.
        assert!(store.delete(&k_cal).unwrap());
        assert!(store.get(&k_cal).unwrap().is_none());

        {
            let guard = backend.inner.lock().unwrap();
            assert_eq!(guard.get_master_key_calls, 1);
            assert_eq!(guard.add_master_key_calls, 1);
            assert_eq!(guard.list_legacy_calls, 1);
            let encoded = guard.master_key.as_ref().unwrap();
            assert_eq!(encoded.len(), MASTER_KEY_ENCODED_LEN);
            assert!(encoded.starts_with(MASTER_KEY_PREFIX));
        }

        let marker_bytes = fs::read(secrets_dir.join(LEGACY_MIGRATION_MARKER_FILE)).unwrap();
        let marker_json: serde_json::Value = serde_json::from_slice(&marker_bytes).unwrap();
        assert_eq!(marker_json["version"], 1);
        assert_eq!(marker_json["completed"], true);
        assert_eq!(marker_json["pending"], serde_json::json!([]));

        // Simulate next app launch with a brand new store instance sharing the same backend.
        let next_launch = MasterKeyVaultStore::with_backend(&secrets_dir, SERVICE, backend.clone());
        assert!(next_launch.get(&k_cal).unwrap().is_none());
        assert_eq!(
            next_launch.get(&k_ai).unwrap().unwrap().as_storage(),
            "ai-key-1"
        );
        let guard = backend.inner.lock().unwrap();
        assert_eq!(guard.get_master_key_calls, 2);
        assert_eq!(guard.list_legacy_calls, 1);
        assert_eq!(guard.get_legacy_calls.len(), 4);
    }

    #[test]
    fn vault_fail_closed_access_denied_and_orphaned_vault_guard() {
        let dir = tempfile::tempdir().unwrap();
        let secrets_dir = dir.path().join("secrets");
        let backend = MockVaultKeyBackend::default();
        let k1 = SecretKey::new("acct-1".into()).unwrap();

        let store1 = MasterKeyVaultStore::with_backend(&secrets_dir, SERVICE, backend.clone());
        store1
            .set(&k1, &VaultRecord::from_storage("secret-v1".into()))
            .unwrap();
        let v2_path = secrets_dir.join(k1.dpapi_filename_for(SERVICE));
        let original_bytes = fs::read(&v2_path).unwrap();

        // Simulate AccessDenied (-25293, -128, -25308): must fail closed, zero writes/adds.
        for status in [-25293, -128, -25308] {
            backend.inner.lock().unwrap().get_master_key_err = Some(StoreError::with_status(
                StoreErrorKind::AccessDenied,
                status,
                "Keychain denied",
            ));
            let store_denied =
                MasterKeyVaultStore::with_backend(&secrets_dir, SERVICE, backend.clone());
            assert_eq!(
                store_denied.get(&k1).unwrap_err().kind(),
                StoreErrorKind::AccessDenied
            );
            assert_eq!(
                store_denied
                    .set(&k1, &VaultRecord::from_storage("overwrite".into()))
                    .unwrap_err()
                    .kind(),
                StoreErrorKind::AccessDenied
            );
            assert_eq!(backend.inner.lock().unwrap().add_master_key_calls, 1);
            assert_eq!(fs::read(&v2_path).unwrap(), original_bytes);
        }

        // Unlock Keychain -> retry succeeds with original ciphertext intact.
        backend.inner.lock().unwrap().get_master_key_err = None;
        let store_unlocked =
            MasterKeyVaultStore::with_backend(&secrets_dir, SERVICE, backend.clone());
        assert_eq!(
            store_unlocked.get(&k1).unwrap().unwrap().as_storage(),
            "secret-v1"
        );

        // Corrupt Master Key format -> fail closed without regenerating.
        let saved_master = backend.inner.lock().unwrap().master_key.take();
        backend.inner.lock().unwrap().master_key = Some(b"bad-key".to_vec());
        let store_corrupt =
            MasterKeyVaultStore::with_backend(&secrets_dir, SERVICE, backend.clone());
        assert_eq!(
            store_corrupt.get(&k1).unwrap_err().kind(),
            StoreErrorKind::CorruptRecord
        );
        assert_eq!(backend.inner.lock().unwrap().add_master_key_calls, 1);

        // Orphaned Vault Guard: v2-* exists on disk, Master Key missing (errSecItemNotFound) -> Unavailable.
        backend.inner.lock().unwrap().master_key = None;
        let store_orphan =
            MasterKeyVaultStore::with_backend(&secrets_dir, SERVICE, backend.clone());
        let other = SecretKey::new("acct-other".into()).unwrap();
        assert_eq!(
            store_orphan.get(&k1).unwrap_err().kind(),
            StoreErrorKind::Unavailable
        );
        assert_eq!(
            store_orphan.get(&other).unwrap_err().kind(),
            StoreErrorKind::Unavailable
        );
        assert_eq!(
            store_orphan
                .set(&other, &VaultRecord::from_storage("should-fail".into()))
                .unwrap_err()
                .kind(),
            StoreErrorKind::Unavailable
        );
        assert_eq!(backend.inner.lock().unwrap().add_master_key_calls, 1);
        assert_eq!(fs::read(&v2_path).unwrap(), original_bytes);

        // Concurrent add_master_key_if_absent race winner adoption on fresh directory.
        let race_dir = tempfile::tempdir().unwrap();
        let race_backend = MockVaultKeyBackend::default();
        race_backend
            .inner
            .lock()
            .unwrap()
            .add_master_key_race_winner = saved_master;
        let race_store = MasterKeyVaultStore::with_backend(
            race_dir.path().join("secrets"),
            SERVICE,
            race_backend,
        );
        race_store
            .set(&k1, &VaultRecord::from_storage("race-ok".into()))
            .unwrap();
        assert_eq!(
            race_store.get(&k1).unwrap().unwrap().as_storage(),
            "race-ok"
        );
    }

    #[test]
    fn vault_partial_migration_resume_and_existing_v2_precedence() {
        let dir = tempfile::tempdir().unwrap();
        let secrets_dir = dir.path().join("secrets");
        let backend = MockVaultKeyBackend::with_legacy(vec![
            ("acct-1", "legacy-1"),
            ("acct-2", "legacy-2"),
            ("acct-3", "legacy-3"),
            ("acct-4", "legacy-4"),
            ("acct-existing", "stale-legacy-value"),
        ]);

        // Pre-seed Master Key and a newer local v2 file for `acct-existing`.
        let winner_key = encode_master_key(&generate_master_key().unwrap()).to_vec();
        {
            let mut guard = backend.inner.lock().unwrap();
            guard.master_key = Some(winner_key.clone());
            guard.legacy_errors.insert(
                "acct-2".into(),
                StoreError::with_status(StoreErrorKind::AccessDenied, -128, "User canceled"),
            );
        }
        let key_bytes = decode_master_key(&winner_key).unwrap();
        let pre_store = FileSecretStore::open_or_create_strict(
            &secrets_dir,
            SERVICE,
            Mmv1Codec::new(key_bytes),
        )
        .unwrap();
        let k_existing = SecretKey::new("acct-existing".into()).unwrap();
        pre_store
            .set(
                &k_existing,
                &VaultRecord::from_storage("local-newer-value".into()),
            )
            .unwrap();

        let store = MasterKeyVaultStore::with_backend(&secrets_dir, SERVICE, backend.clone());
        let k1 = SecretKey::new("acct-1".into()).unwrap();
        let k2 = SecretKey::new("acct-2".into()).unwrap();
        let k3 = SecretKey::new("acct-3".into()).unwrap();
        let k4 = SecretKey::new("acct-4".into()).unwrap();
        let k_unlisted = SecretKey::new("unlisted".into()).unwrap();

        // Batch stops on `acct-2` AccessDenied and pauses legacy batch migration for this instance.
        assert_eq!(store.get(&k1).unwrap().unwrap().as_storage(), "legacy-1");
        {
            let guard = backend.inner.lock().unwrap();
            assert_eq!(
                guard
                    .get_legacy_calls
                    .iter()
                    .filter(|acct| acct.as_str() == "acct-2")
                    .count(),
                1
            );
            assert!(!guard.get_legacy_calls.contains(&"acct-3".to_owned()));
            assert!(!guard.get_legacy_calls.contains(&"acct-4".to_owned()));
            assert!(!guard.get_legacy_calls.contains(&"acct-existing".to_owned()));
        }

        // Subsequent reads for non-pending keys (`k1`, `k_unlisted`) incur zero legacy Keychain calls.
        assert_eq!(store.get(&k1).unwrap().unwrap().as_storage(), "legacy-1");
        assert!(store.get(&k_unlisted).unwrap().is_none());
        assert_eq!(
            backend
                .inner
                .lock()
                .unwrap()
                .get_legacy_calls
                .iter()
                .filter(|acct| acct.as_str() == "acct-2")
                .count(),
            1
        );

        // Explicit read on blocked pending key `k2` tries only `acct-2`, then `get(&k1)` / `get(&k_unlisted)`
        // still make zero additional `get_legacy_secret("acct-2")` calls.
        assert_eq!(
            store.get(&k2).unwrap_err().kind(),
            StoreErrorKind::AccessDenied
        );
        assert_eq!(store.get(&k1).unwrap().unwrap().as_storage(), "legacy-1");
        assert!(store.get(&k_unlisted).unwrap().is_none());

        {
            let guard = backend.inner.lock().unwrap();
            assert_eq!(
                guard
                    .get_legacy_calls
                    .iter()
                    .filter(|acct| acct.as_str() == "acct-2")
                    .count(),
                2
            );
            assert!(!guard.get_legacy_calls.contains(&"acct-3".to_owned()));
            assert!(!guard.get_legacy_calls.contains(&"acct-4".to_owned()));
            assert!(!guard.get_legacy_calls.contains(&"acct-existing".to_owned()));
        }

        let marker: serde_json::Value = serde_json::from_slice(
            &fs::read(secrets_dir.join(LEGACY_MIGRATION_MARKER_FILE)).unwrap(),
        )
        .unwrap();
        assert_eq!(marker["completed"], false);
        assert_eq!(
            marker["pending"],
            serde_json::json!(["acct-2", "acct-3", "acct-4", "acct-existing"])
        );

        // While paused: `get(&k3)` migrates only `acct-3` on demand, and `set` deducts from `pending`
        // without re-scanning blocked `acct-2` or triggering `drain_pending_after_set`.
        assert_eq!(store.get(&k3).unwrap().unwrap().as_storage(), "legacy-3");
        store
            .set(&k4, &VaultRecord::from_storage("override-4".into()))
            .unwrap();
        store
            .set(
                &k_unlisted,
                &VaultRecord::from_storage("unlisted-v2".into()),
            )
            .unwrap();
        {
            let guard = backend.inner.lock().unwrap();
            assert_eq!(
                guard
                    .get_legacy_calls
                    .iter()
                    .filter(|acct| acct.as_str() == "acct-2")
                    .count(),
                2
            );
            assert!(!guard.get_legacy_calls.contains(&"acct-4".to_owned()));
            assert!(!guard.get_legacy_calls.contains(&"acct-existing".to_owned()));
        }
        let marker_paused: serde_json::Value = serde_json::from_slice(
            &fs::read(secrets_dir.join(LEGACY_MIGRATION_MARKER_FILE)).unwrap(),
        )
        .unwrap();
        assert_eq!(marker_paused["completed"], false);
        assert_eq!(
            marker_paused["pending"],
            serde_json::json!(["acct-2", "acct-existing"])
        );

        // Unblock `acct-2` and resume on a fresh store instance (`legacy_batch_paused` resets to false).
        backend.inner.lock().unwrap().legacy_errors.clear();
        let resumed = MasterKeyVaultStore::with_backend(&secrets_dir, SERVICE, backend.clone());
        assert_eq!(
            resumed.get(&k_existing).unwrap().unwrap().as_storage(),
            "local-newer-value"
        );
        assert_eq!(resumed.get(&k2).unwrap().unwrap().as_storage(), "legacy-2");
        assert_eq!(resumed.get(&k3).unwrap().unwrap().as_storage(), "legacy-3");
        assert_eq!(
            resumed.get(&k4).unwrap().unwrap().as_storage(),
            "override-4"
        );
        assert_eq!(
            resumed.get(&k_unlisted).unwrap().unwrap().as_storage(),
            "unlisted-v2"
        );

        // Local existing v2 file was never overwritten or even fetched from legacy Keychain.
        assert!(!backend
            .inner
            .lock()
            .unwrap()
            .get_legacy_calls
            .contains(&"acct-existing".to_owned()));
        let marker_done: serde_json::Value = serde_json::from_slice(
            &fs::read(secrets_dir.join(LEGACY_MIGRATION_MARKER_FILE)).unwrap(),
        )
        .unwrap();
        assert_eq!(marker_done["completed"], true);
        assert_eq!(marker_done["pending"], serde_json::json!([]));

        // Verify concurrent fresh-start serialization (single legacy discovery, zero resurrection on delete,
        // and `set` clearing the last pending item while `legacy_batch_paused == true`).
        let conc_dir = tempfile::tempdir().unwrap();
        let conc_secrets_dir = conc_dir.path().join("secrets");
        let conc_backend = MockVaultKeyBackend::with_legacy(vec![
            ("acct-1", "conc-1"),
            ("acct-2", "conc-2"),
            ("acct-del", "conc-del"),
        ]);
        conc_backend.inner.lock().unwrap().legacy_errors.insert(
            "acct-2".into(),
            StoreError::with_status(StoreErrorKind::AccessDenied, -128, "User canceled"),
        );
        let conc_store =
            MasterKeyVaultStore::with_backend(&conc_secrets_dir, SERVICE, conc_backend.clone());
        let k_del = SecretKey::new("acct-del".into()).unwrap();
        let k_conc_write = SecretKey::new("unlisted-write".into()).unwrap();
        let barrier = std::sync::Barrier::new(6);
        std::thread::scope(|scope| {
            for _ in 0..3 {
                let s = conc_store.clone();
                let b = &barrier;
                let key = &k1;
                scope.spawn(move || {
                    b.wait();
                    assert_eq!(s.get(key).unwrap().unwrap().as_storage(), "conc-1");
                });
            }
            {
                let s = conc_store.clone();
                let b = &barrier;
                let key = &k_unlisted;
                scope.spawn(move || {
                    b.wait();
                    assert!(s.get(key).unwrap().is_none());
                });
            }
            {
                let s = conc_store.clone();
                let b = &barrier;
                let key = &k_conc_write;
                scope.spawn(move || {
                    b.wait();
                    s.set(key, &VaultRecord::from_storage("conc-u".into()))
                        .unwrap();
                });
            }
            {
                let s = conc_store.clone();
                let b = &barrier;
                let key = &k_del;
                scope.spawn(move || {
                    b.wait();
                    let _ = s.delete(key).unwrap();
                });
            }
        });
        assert_eq!(
            conc_store.get(&k_conc_write).unwrap().unwrap().as_storage(),
            "conc-u"
        );
        {
            let guard = conc_backend.inner.lock().unwrap();
            assert_eq!(guard.list_legacy_calls, 1);
            assert_eq!(
                guard
                    .get_legacy_calls
                    .iter()
                    .filter(|acct| acct.as_str() == "acct-2")
                    .count(),
                1
            );
        }
        conc_store
            .set(&k2, &VaultRecord::from_storage("override-2".into()))
            .unwrap();
        assert_eq!(
            conc_backend
                .inner
                .lock()
                .unwrap()
                .get_legacy_calls
                .iter()
                .filter(|acct| acct.as_str() == "acct-2")
                .count(),
            1
        );
        let conc_marker: serde_json::Value = serde_json::from_slice(
            &fs::read(conc_secrets_dir.join(LEGACY_MIGRATION_MARKER_FILE)).unwrap(),
        )
        .unwrap();
        assert_eq!(conc_marker["completed"], true);
        assert_eq!(conc_marker["pending"], serde_json::json!([]));

        conc_backend.inner.lock().unwrap().legacy_errors.clear();
        let conc_relaunch =
            MasterKeyVaultStore::with_backend(&conc_secrets_dir, SERVICE, conc_backend.clone());
        assert_eq!(
            conc_relaunch.get(&k1).unwrap().unwrap().as_storage(),
            "conc-1"
        );
        assert_eq!(
            conc_relaunch.get(&k2).unwrap().unwrap().as_storage(),
            "override-2"
        );
        assert!(conc_relaunch.get(&k_del).unwrap().is_none());
        assert_eq!(conc_backend.inner.lock().unwrap().list_legacy_calls, 1);
    }

    #[test]
    fn vault_tamper_aad_mismatch_permissions_and_symlink_rejection() {
        let dir = tempfile::tempdir().unwrap();
        let secrets_dir = dir.path().join("secrets");
        let backend = MockVaultKeyBackend::default();
        let store = MasterKeyVaultStore::with_backend(&secrets_dir, SERVICE, backend.clone());

        let k_a = SecretKey::new("acct-a".into()).unwrap();
        let k_b = SecretKey::new("acct-b".into()).unwrap();
        let k_tamper = SecretKey::new("acct-tamper".into()).unwrap();
        store
            .set(&k_a, &VaultRecord::from_storage("secret-a".into()))
            .unwrap();
        store
            .set(&k_tamper, &VaultRecord::from_storage("secret-t".into()))
            .unwrap();

        // Cross-account and cross-service AAD swap attacks -> CorruptRecord.
        let path_a = secrets_dir.join(k_a.dpapi_filename_for(SERVICE));
        let bytes_a = fs::read(&path_a).unwrap();
        write_atomic_secret_file(&secrets_dir, &k_b.dpapi_filename_for(SERVICE), &bytes_a).unwrap();
        assert_eq!(
            store.get(&k_b).unwrap_err().kind(),
            StoreErrorKind::CorruptRecord
        );
        assert!(store.delete(&k_b).unwrap());

        let other_dir = tempfile::tempdir().unwrap();
        let other_secrets_dir = other_dir.path().join("secrets");
        let other_store =
            MasterKeyVaultStore::with_backend(&other_secrets_dir, "other-service", backend.clone());
        let seed_other = SecretKey::new("seed".into()).unwrap();
        other_store
            .set(&seed_other, &VaultRecord::from_storage("ok".into()))
            .unwrap();
        write_atomic_secret_file(
            &other_secrets_dir,
            &k_a.dpapi_filename_for("other-service"),
            &bytes_a,
        )
        .unwrap();
        assert_eq!(
            other_store.get(&k_a).unwrap_err().kind(),
            StoreErrorKind::CorruptRecord
        );

        // Single-bit ciphertext tamper -> CorruptRecord.
        let path_tamper = secrets_dir.join(k_tamper.dpapi_filename_for(SERVICE));
        let mut tampered = fs::read(&path_tamper).unwrap();
        let last = tampered.len() - 1;
        tampered[last] ^= 0x01;
        fs::write(&path_tamper, &tampered).unwrap();
        assert_eq!(
            store.get(&k_tamper).unwrap_err().kind(),
            StoreErrorKind::CorruptRecord
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::{symlink, PermissionsExt as _};

            // Loose permissions (0o644) on secret file and migration marker must fail closed.
            fs::set_permissions(&path_a, fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(
                store.get(&k_a).unwrap_err().kind(),
                StoreErrorKind::UnsafePath
            );
            fs::set_permissions(&path_a, fs::Permissions::from_mode(0o600)).unwrap();

            let marker_path = secrets_dir.join(LEGACY_MIGRATION_MARKER_FILE);
            fs::set_permissions(&marker_path, fs::Permissions::from_mode(0o644)).unwrap();
            let store_loose_marker =
                MasterKeyVaultStore::with_backend(&secrets_dir, SERVICE, backend.clone());
            assert_eq!(
                store_loose_marker.get(&k_a).unwrap_err().kind(),
                StoreErrorKind::UnsafePath
            );
            fs::set_permissions(&marker_path, fs::Permissions::from_mode(0o600)).unwrap();

            // Corrupt migration state fails closed with CorruptRecord.
            let saved_marker = fs::read(&marker_path).unwrap();
            fs::write(
                &marker_path,
                br#"{"version":1,"completed":true,"pending":["x"]}"#,
            )
            .unwrap();
            let store_bad_marker =
                MasterKeyVaultStore::with_backend(&secrets_dir, SERVICE, backend.clone());
            assert_eq!(
                store_bad_marker.get(&k_a).unwrap_err().kind(),
                StoreErrorKind::CorruptRecord
            );
            fs::write(&marker_path, &saved_marker).unwrap();

            // Symlink v2 file & symlink vault directory must fail closed with UnsafePath.
            let k_sym = SecretKey::new("acct-sym".into()).unwrap();
            symlink(&path_a, secrets_dir.join(k_sym.dpapi_filename_for(SERVICE))).unwrap();
            assert_eq!(
                store.get(&k_sym).unwrap_err().kind(),
                StoreErrorKind::UnsafePath
            );

            let linked_dir = dir.path().join("linked-secrets");
            symlink(&secrets_dir, &linked_dir).unwrap();
            let store_sym_dir =
                MasterKeyVaultStore::with_backend(&linked_dir, SERVICE, backend.clone());
            assert_eq!(
                store_sym_dir.get(&k_a).unwrap_err().kind(),
                StoreErrorKind::UnsafePath
            );
        }
    }

    #[test]
    fn vault_steady_state_get_behavior_concurrency_and_dir_hardening() {
        let dir = tempfile::tempdir().unwrap();
        let secrets_dir = dir.path().join("secrets");
        let backend = MockVaultKeyBackend::default();
        let store = MasterKeyVaultStore::with_backend(&secrets_dir, SERVICE, backend.clone());

        let k1 = SecretKey::new("steady-1".into()).unwrap();
        let k2 = SecretKey::new("steady-2".into()).unwrap();
        let k_missing = SecretKey::new("steady-missing".into()).unwrap();

        store
            .set(&k1, &VaultRecord::from_storage("val-1".into()))
            .unwrap();
        store
            .set(&k2, &VaultRecord::from_storage("val-2".into()))
            .unwrap();

        {
            let state = store.state.read().unwrap();
            assert!(state.migration_completed);
            assert!(state.master_key.is_some());
        }
        let baseline_master_calls = backend.inner.lock().unwrap().get_master_key_calls;
        let baseline_legacy_calls = backend.inner.lock().unwrap().list_legacy_calls;

        // Concurrent steady-state reads execute without additional Keychain calls.
        let barrier = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            for idx in 0..4 {
                let s = store.clone();
                let b = &barrier;
                let k1 = &k1;
                let k2 = &k2;
                let k_missing = &k_missing;
                scope.spawn(move || {
                    b.wait();
                    for _ in 0..8 {
                        if idx % 2 == 0 {
                            assert_eq!(s.get(k1).unwrap().unwrap().as_storage(), "val-1");
                        } else {
                            assert_eq!(s.get(k2).unwrap().unwrap().as_storage(), "val-2");
                        }
                        assert!(s.get(k_missing).unwrap().is_none());
                    }
                });
            }
        });
        {
            let guard = backend.inner.lock().unwrap();
            assert_eq!(guard.get_master_key_calls, baseline_master_calls);
            assert_eq!(guard.list_legacy_calls, baseline_legacy_calls);
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::{symlink, PermissionsExt as _};

            // Steady-state fast path still fails closed when directory permissions loosen to 0o777.
            fs::set_permissions(&secrets_dir, fs::Permissions::from_mode(0o777)).unwrap();
            assert_eq!(
                store.get(&k1).unwrap_err().kind(),
                StoreErrorKind::UnsafePath
            );
            assert_eq!(
                store
                    .set(&k1, &VaultRecord::from_storage("blocked".into()))
                    .unwrap_err()
                    .kind(),
                StoreErrorKind::UnsafePath
            );
            assert_eq!(
                store.delete(&k1).unwrap_err().kind(),
                StoreErrorKind::UnsafePath
            );
            fs::set_permissions(&secrets_dir, fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(store.get(&k1).unwrap().unwrap().as_storage(), "val-1");

            // Steady-state fast path still rejects symlink targets.
            let k_sym = SecretKey::new("steady-sym".into()).unwrap();
            let path_1 = secrets_dir.join(k1.dpapi_filename_for(SERVICE));
            symlink(&path_1, secrets_dir.join(k_sym.dpapi_filename_for(SERVICE))).unwrap();
            assert_eq!(
                store.get(&k_sym).unwrap_err().kind(),
                StoreErrorKind::UnsafePath
            );

            // Fresh store on an existing 0o777 directory fails closed on get/set/delete.
            let loose_dir = dir.path().join("loose-vault-dir");
            fs::create_dir(&loose_dir).unwrap();
            fs::set_permissions(&loose_dir, fs::Permissions::from_mode(0o777)).unwrap();
            let loose_store =
                MasterKeyVaultStore::with_backend(&loose_dir, SERVICE, backend.clone());
            assert_eq!(
                loose_store.get(&k1).unwrap_err().kind(),
                StoreErrorKind::UnsafePath
            );
            assert_eq!(
                loose_store
                    .set(&k1, &VaultRecord::from_storage("blocked".into()))
                    .unwrap_err()
                    .kind(),
                StoreErrorKind::UnsafePath
            );
            assert_eq!(
                loose_store.delete(&k1).unwrap_err().kind(),
                StoreErrorKind::UnsafePath
            );
        }
    }

    #[test]
    fn vault_concurrent_get_set_delete_no_nlink_or_io_race() {
        let dir = tempfile::tempdir().unwrap();
        let secrets_dir = dir.path().join("secrets");
        let backend = MockVaultKeyBackend::default();
        let store = MasterKeyVaultStore::with_backend(&secrets_dir, SERVICE, backend.clone());

        let k_rw = SecretKey::new("race-rw".into()).unwrap();
        let k_del = SecretKey::new("race-del".into()).unwrap();

        store
            .set(&k_rw, &VaultRecord::from_storage("val-init".into()))
            .unwrap();
        store
            .set(&k_del, &VaultRecord::from_storage("del-init".into()))
            .unwrap();

        {
            let state = store.state.read().unwrap();
            assert!(state.migration_completed);
            assert!(state.master_key.is_some());
        }
        let baseline_master_calls = backend.inner.lock().unwrap().get_master_key_calls;
        let baseline_legacy_calls = backend.inner.lock().unwrap().list_legacy_calls;

        let barrier = std::sync::Barrier::new(7);
        std::thread::scope(|scope| {
            // 4 high-frequency concurrent readers on both keys.
            for _ in 0..4 {
                let s = store.clone();
                let b = &barrier;
                let k_rw = &k_rw;
                let k_del = &k_del;
                scope.spawn(move || {
                    b.wait();
                    for _ in 0..120 {
                        let rec = s
                            .get(k_rw)
                            .expect("concurrent get(k_rw) must not hit UnsafePath/Io")
                            .expect("k_rw must always exist");
                        assert!(
                            rec.as_storage().starts_with("val-"),
                            "unexpected value for k_rw: {}",
                            rec.as_storage()
                        );

                        let del_res = s
                            .get(k_del)
                            .expect("concurrent get(k_del) must not hit UnsafePath/Io");
                        if let Some(rec) = del_res {
                            assert!(
                                rec.as_storage().starts_with("del-"),
                                "unexpected value for k_del: {}",
                                rec.as_storage()
                            );
                        }
                    }
                });
            }

            // 2 concurrent writers hammering atomic rename on `k_rw`.
            for writer_id in 0..2 {
                let s = store.clone();
                let b = &barrier;
                let k_rw = &k_rw;
                scope.spawn(move || {
                    b.wait();
                    for iter in 0..100 {
                        s.set(
                            k_rw,
                            &VaultRecord::from_storage(format!("val-{writer_id}-{iter}")),
                        )
                        .expect("concurrent set(k_rw) must succeed");
                    }
                });
            }

            // 1 concurrent writer/deleter toggling `set()` and `delete()` on `k_del`.
            {
                let s = store.clone();
                let b = &barrier;
                let k_del = &k_del;
                scope.spawn(move || {
                    b.wait();
                    for iter in 0..100 {
                        s.set(k_del, &VaultRecord::from_storage(format!("del-{iter}")))
                            .expect("concurrent set(k_del) must succeed");
                        let _ = s
                            .delete(k_del)
                            .expect("concurrent delete(k_del) must succeed");
                    }
                });
            }
        });

        let final_rw = store.get(&k_rw).unwrap().unwrap();
        assert!(final_rw.as_storage().starts_with("val-"));
        assert!(store.get(&k_del).unwrap().is_none());

        let guard = backend.inner.lock().unwrap();
        assert_eq!(guard.get_master_key_calls, baseline_master_calls);
        assert_eq!(guard.list_legacy_calls, baseline_legacy_calls);
    }
}
