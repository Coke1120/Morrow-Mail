# macOS Single Master Key Keychain Vault (`MK-S1` / `MK-S2`)

Status: accepted (`MK-S1` merged in `#1172` at `578bbcf1b1c604c491d74c11558e965c48127a73`; `MK-S2` wires `morrow-desktop-macos`).

## Context

macOS release builds currently use ad-hoc code signing (`codesign --force --sign -`), so every app update changes the binary `cdhash`. Historically, `morrow-desktop-macos` used `KeychainStore::default_store()`, which stored every `SecretKey` (mailbox credentials, OAuth tokens, feature-scoped `:calendar` / `:bundle` / `:rules` / `:vacation` tokens, AI keys, and bot grants) as a separate `kSecClassGenericPassword` item under `kSecAttrService = "morrow-mail"`. Because `login.keychain-db` binds per-item `SecAccessRef` ACLs to the creating binary's `cdhash`, each app update invalidated every item's ACL and triggered repeated macOS Keychain unlock prompts on startup and background sync while holding `LiveCore`'s effects mutex.

Switching immediately to an Apple Developer ID Application certificate and notarization is not yet active in CI. Until Developer ID signing is in place (and even alongside it to minimize `securityd` IPC overhead), macOS needs an envelope-encryption model analogous to Electron `safeStorage` so upgrades prompt for Keychain access at most once per launch.

## Decision

1. **Single Keychain Master Key in an isolated service (`morrow-secrets-store::vault`)**
   - Store a single 256-bit CSPRNG (`getrandom`) Master Key in macOS Keychain under dedicated identifiers `MACOS_MASTER_KEY_SERVICE = "morrow-mail-vault"` and `MACOS_MASTER_KEY_ACCOUNT = "master-key-v1"`, encoded as 69-byte ASCII `mmk1:<64 lowercase hex>` inside `Zeroizing` buffers.
   - Keep `MacKeychainVaultStore::service()` returning `"morrow-mail"` (`SERVICE`) so record naming and status contracts remain compatible, while `MacOsEffects::secrets_status()` reports `"mode": "keychain"`, `"envelope": "master-key-aead-v1"`, `"masterKeyService": "morrow-mail-vault"`, `"sandboxed": false`, and `"service": "morrow-mail"`.
   - Production Master Key access uses `SecItemCopyMatching` and `SecItemAdd` only (`keychain_add_if_absent`); `SecItemUpdate` and `SecItemDelete` are never called on the Master Key. Once unlocked or created, the `[u8; 32]` key is cached in `Arc<Mutex<VaultRuntimeState>>` inside `Zeroizing<[u8; 32]>`, bounding Master Key Keychain reads to at most once per process.

2. **Profile-local `MMV1` AEAD records with `(service, account)` AAD (`<profile_dir>/secrets/`)**
   - Store sealed records per `SecretKey` in `<profile_dir>/secrets/v2-<sha256>.dpapi`, reusing `FileSecretStore` (`0o700` non-symlink directory, `OFlags::NOFOLLOW | CLOEXEC`, `nlink == 1`, `0o600` temp file with `create_new` + `sync_all` + atomic `rename`, bounded `<= 2 MiB` ciphertext reads, and Windows legacy filename fallback disabled).
   - Seal records using `AES-256-GCM` (`aes-gcm`) with a fresh 12-byte CSPRNG nonce per write and layout `b"MMV1" || nonce (12B) || ciphertext_with_tag`.
   - Bind `(service, account)` into AEAD Associated Authenticated Data (`b"morrow-secrets-store:mmv1\0" || le_u64(service.len()) || service || le_u64(account.len()) || account`) so swapping ciphertext files across keys fails tag verification (`StoreErrorKind::CorruptRecord`).

3. **Fail-closed guarantees**
   - Keychain denial (`errSecAuthFailed`, `errSecUserCanceled`, `errSecInteractionNotAllowed`), other non-not-found `OSStatus` failures, or malformed `mmk1:` payloads fail closed (`AccessDenied`, `Unavailable`, or `CorruptRecord`) without caching failures, touching vault files, or minting a replacement Master Key.
   - **Orphaned vault guard**: if `SecItemCopyMatching` returns `errSecItemNotFound` while `<profile_dir>/secrets/` already contains any `v2-*` ciphertext file, fail closed with `StoreErrorKind::Unavailable` and never overwrite or mint a new Master Key.
   - **Lazy construction**: `MacKeychainVaultStore::new(profile_dir.join("secrets"), SERVICE)` performs zero Keychain calls and creates zero directories until a secret read/write/delete executes.

4. **Lossless one-way legacy Keychain migration (`.legacy-keychain-migration-v1.json`)**
   - On first vault operation when `<profile_dir>/secrets/.legacy-keychain-migration-v1.json` does not exist, inventory legacy `"morrow-mail"` items using `os_ffi::keychain_list_accounts` (`kSecReturnAttributes` + `kSecMatchLimitAll`, without `kSecReturnData`), incurring zero Keychain decrypt prompts.
   - If legacy accounts are empty, atomically write `{"version": 1, "completed": true, "pending": []}` (`0o600`).
   - If non-empty, drain pending legacy accounts once via read-only `os_ffi::keychain_get` into `MMV1` files without overwriting existing `v2-*` files and without deleting legacy Keychain items (preserving downgrade safety).
   - If a legacy item returns `AccessDenied` during the migration pass, immediately pause the batch (`legacy_batch_paused`), persist remaining `pending` keys (`completed: false`), and stop prompting for remaining items. Any successful `set` or `delete` removes the key from `pending` so deleted credentials never resurrect from the legacy Keychain.
   - Once `pending` is empty (`completed: true`), future launches and upgrades never query legacy `service = "morrow-mail"` again.

5. **Runtime wiring and smoke/sandbox fence (`rust/desktop-macos/src/live.rs`)**
   - Replace `MacOsSecrets::Keychain(KeychainStore)` with `MacOsSecrets::Vault(MacKeychainVaultStore)`.
   - Pass `profile_dir: &Path` to `MacOsEffects::new_with_options` and `new_with_options_and_memory`. When `ProfileMode::SandboxedTemp`, `smoke == true`, or `MORROW_MAIL_SECRETS == "memory"` holds, `MacOsEffects` stays on `MacOsSecrets::Memory(MemorySandboxSecrets)` and never instantiates `MacKeychainVaultStore` or creates `<profile_dir>/secrets`.

## Consequences

- **First upgrade adopting `MK-S2` (`v2.3.0` to next release)**: macOS may prompt once per existing legacy `"morrow-mail"` item under old ad-hoc ACLs during the one-time read-only migration drain.
- **All subsequent launches and future ad-hoc upgrades**: legacy Keychain items are never queried again; at most one Master Key read (`morrow-mail-vault / master-key-v1`) occurs per process, and background sync / multi-account reads incur zero Keychain IPC.
- **Validation**: `scripts/check-rust-secrets-store.cjs` exercises `MockVaultKeyBackend` end-to-end with `MORROW_MAIL_SECRETS=memory` (zero real Keychain access), and `scripts/check-rust-desktop-macos-live.cjs` asserts `!fs.existsSync(path.join(..., "secrets"))` across `--live-profile --smoke`, `--default-live-smoke`, and `MORROW_MAIL_SECRETS=memory` runs.
