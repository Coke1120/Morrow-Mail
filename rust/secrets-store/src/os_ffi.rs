//! Isolated OS credential FFI adapters (macOS Security.framework and Windows DPAPI).
//!
//! All `unsafe` FFI calls for native credential storage are confined to this single module.
//! Secrets are never passed via child process `argv` and sensitive buffers are wrapped in
//! `Zeroizing` / zeroized before freeing OS-allocated heap memory.

#[cfg(any(target_os = "macos", windows))]
use crate::{StoreError, StoreErrorKind, MAX_SECRET_BYTES};
#[cfg(any(target_os = "macos", windows))]
use zeroize::Zeroizing;

#[cfg(target_os = "macos")]
mod macos {
    use super::{StoreError, StoreErrorKind, Zeroizing, MAX_SECRET_BYTES};
    use core_foundation::array::{CFArray, CFArrayRef};
    use core_foundation::base::{CFType, TCFType};
    use core_foundation::boolean::CFBoolean;
    use core_foundation::data::CFData;
    use core_foundation::dictionary::{
        CFDictionary, CFDictionaryGetValueIfPresent, CFDictionaryRef,
    };
    use core_foundation::string::CFString;
    use core_foundation_sys::base::{CFGetTypeID, CFRelease, CFTypeRef, OSStatus};
    use core_foundation_sys::data::CFDataRef;
    use core_foundation_sys::string::CFStringRef;
    use security_framework_sys::base::{
        errSecAuthFailed, errSecDuplicateItem, errSecItemNotFound, errSecSuccess,
    };
    use security_framework_sys::item::{
        kSecAttrAccount, kSecAttrService, kSecClass, kSecClassGenericPassword, kSecMatchLimit,
        kSecMatchLimitAll, kSecReturnAttributes, kSecReturnData, kSecValueData,
    };
    use security_framework_sys::keychain_item::{
        SecItemAdd, SecItemCopyMatching, SecItemDelete, SecItemUpdate,
    };

    const ERR_SEC_USER_CANCELED: OSStatus = -128;
    const ERR_SEC_INTERACTION_NOT_ALLOWED: OSStatus = -25308;

    #[link(name = "Security", kind = "framework")]
    extern "C" {
        static kSecMatchLimitOne: CFStringRef;
    }

    struct CfRefGuard(CFTypeRef);

    impl Drop for CfRefGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    CFRelease(self.0);
                }
            }
        }
    }

    fn base_query_pairs(service: &str, account: &str) -> [(CFString, CFType); 3] {
        // SAFETY: `kSecClass`, `kSecClassGenericPassword`, `kSecAttrService`, and `kSecAttrAccount`
        // are static CoreFoundation string constants exported by Security.framework.
        unsafe {
            [
                (
                    CFString::wrap_under_get_rule(kSecClass),
                    CFString::wrap_under_get_rule(kSecClassGenericPassword).into_CFType(),
                ),
                (
                    CFString::wrap_under_get_rule(kSecAttrService),
                    CFString::new(service).into_CFType(),
                ),
                (
                    CFString::wrap_under_get_rule(kSecAttrAccount),
                    CFString::new(account).into_CFType(),
                ),
            ]
        }
    }

    fn map_os_status(status: OSStatus, context: &'static str) -> StoreError {
        let kind = if status == errSecAuthFailed
            || status == ERR_SEC_INTERACTION_NOT_ALLOWED
            || status == ERR_SEC_USER_CANCELED
        {
            StoreErrorKind::AccessDenied
        } else {
            StoreErrorKind::Unavailable
        };
        StoreError::with_status(kind, status, context)
    }

    pub(crate) fn keychain_get(
        service: &str,
        account: &str,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, StoreError> {
        let [c, s, a] = base_query_pairs(service, account);
        // SAFETY: `kSecReturnData`, `kSecMatchLimit`, and `kSecMatchLimitOne` are static
        // CoreFoundation string constants exported by Security.framework.
        let pairs = unsafe {
            [
                c,
                s,
                a,
                (
                    CFString::wrap_under_get_rule(kSecReturnData),
                    CFBoolean::true_value().into_CFType(),
                ),
                (
                    CFString::wrap_under_get_rule(kSecMatchLimit),
                    CFString::wrap_under_get_rule(kSecMatchLimitOne).into_CFType(),
                ),
            ]
        };
        let query = CFDictionary::from_CFType_pairs(&pairs);
        let mut result: CFTypeRef = std::ptr::null();
        let status = unsafe { SecItemCopyMatching(query.as_concrete_TypeRef(), &mut result) };
        if status == errSecItemNotFound {
            return Ok(None);
        }
        if status != errSecSuccess {
            let _guard = CfRefGuard(result);
            return Err(map_os_status(status, "macOS Keychain lookup failed"));
        }
        if result.is_null() {
            return Err(StoreError::new(
                StoreErrorKind::CorruptRecord,
                "macOS Keychain returned null data",
            ));
        }

        let type_id = unsafe { CFGetTypeID(result) };
        if type_id != CFData::type_id() {
            let _guard = CfRefGuard(result);
            return Err(StoreError::new(
                StoreErrorKind::CorruptRecord,
                "macOS Keychain returned non-data item",
            ));
        }

        // SAFETY: `SecItemCopyMatching` follows the CoreFoundation Create rule on `result`,
        // and we just verified its CFTypeID equals `CFData::type_id()`.
        let cf_data = unsafe { CFData::wrap_under_create_rule(result as CFDataRef) };
        let bytes = cf_data.bytes();
        if bytes.len() > MAX_SECRET_BYTES {
            return Err(StoreError::new(
                StoreErrorKind::SecretTooLarge,
                "macOS Keychain item exceeds maximum secret size",
            ));
        }
        let mut out = Zeroizing::new(Vec::with_capacity(bytes.len()));
        out.extend_from_slice(bytes);
        Ok(Some(out))
    }

    pub(crate) fn keychain_set(
        service: &str,
        account: &str,
        secret: &[u8],
    ) -> Result<(), StoreError> {
        let [c, s, a] = base_query_pairs(service, account);
        let value_key = unsafe { CFString::wrap_under_get_rule(kSecValueData) };
        let value_data = CFData::from_buffer(secret).into_CFType();

        let add_pairs = [
            c.clone(),
            s.clone(),
            a.clone(),
            (value_key.clone(), value_data.clone()),
        ];
        let add_attrs = CFDictionary::from_CFType_pairs(&add_pairs);
        let mut result: CFTypeRef = std::ptr::null();
        let status = unsafe { SecItemAdd(add_attrs.as_concrete_TypeRef(), &mut result) };
        let _guard = CfRefGuard(result);

        if status == errSecSuccess {
            return Ok(());
        }
        if status == errSecDuplicateItem {
            let query_pairs = [c, s, a];
            let update_pairs = [(value_key, value_data)];
            let query = CFDictionary::from_CFType_pairs(&query_pairs);
            let update = CFDictionary::from_CFType_pairs(&update_pairs);
            let update_status =
                unsafe { SecItemUpdate(query.as_concrete_TypeRef(), update.as_concrete_TypeRef()) };
            if update_status == errSecSuccess {
                return Ok(());
            }
            return Err(map_os_status(update_status, "macOS Keychain update failed"));
        }

        Err(map_os_status(status, "macOS Keychain store failed"))
    }

    pub(crate) fn keychain_add_if_absent(
        service: &str,
        account: &str,
        secret: &[u8],
    ) -> Result<bool, StoreError> {
        if secret.len() > MAX_SECRET_BYTES {
            return Err(StoreError::new(
                StoreErrorKind::SecretTooLarge,
                "macOS Keychain item exceeds maximum secret size",
            ));
        }
        let [c, s, a] = base_query_pairs(service, account);
        // SAFETY: `kSecValueData` is a static CoreFoundation string constant exported by Security.framework.
        let value_key = unsafe { CFString::wrap_under_get_rule(kSecValueData) };
        let value_data = CFData::from_buffer(secret).into_CFType();

        let add_pairs = [c, s, a, (value_key, value_data)];
        let add_attrs = CFDictionary::from_CFType_pairs(&add_pairs);
        let mut result: CFTypeRef = std::ptr::null();
        // SAFETY: `add_attrs` is a valid CFDictionary and `result` receives at most one retained CFTypeRef.
        let status = unsafe { SecItemAdd(add_attrs.as_concrete_TypeRef(), &mut result) };
        let _guard = CfRefGuard(result);

        if status == errSecSuccess {
            return Ok(true);
        }
        if status == errSecDuplicateItem {
            return Ok(false);
        }
        Err(map_os_status(status, "macOS Keychain add failed"))
    }

    pub(crate) fn keychain_list_accounts(service: &str) -> Result<Vec<String>, StoreError> {
        // SAFETY: `kSecClass`, `kSecClassGenericPassword`, `kSecAttrService`, `kSecReturnAttributes`,
        // `kSecMatchLimit`, and `kSecMatchLimitAll` are static CoreFoundation string constants.
        // We omit `kSecReturnData` so Keychain attributes are listed without decrypting values.
        let pairs = unsafe {
            [
                (
                    CFString::wrap_under_get_rule(kSecClass),
                    CFString::wrap_under_get_rule(kSecClassGenericPassword).into_CFType(),
                ),
                (
                    CFString::wrap_under_get_rule(kSecAttrService),
                    CFString::new(service).into_CFType(),
                ),
                (
                    CFString::wrap_under_get_rule(kSecReturnAttributes),
                    CFBoolean::true_value().into_CFType(),
                ),
                (
                    CFString::wrap_under_get_rule(kSecMatchLimit),
                    CFString::wrap_under_get_rule(kSecMatchLimitAll).into_CFType(),
                ),
            ]
        };
        let query = CFDictionary::from_CFType_pairs(&pairs);
        let mut result: CFTypeRef = std::ptr::null();
        // SAFETY: `query` is a valid CFDictionary and `result` receives a Create-rule CFTypeRef on success.
        let status = unsafe { SecItemCopyMatching(query.as_concrete_TypeRef(), &mut result) };
        if status == errSecItemNotFound {
            let _guard = CfRefGuard(result);
            return Ok(Vec::new());
        }
        if status != errSecSuccess {
            let _guard = CfRefGuard(result);
            return Err(map_os_status(
                status,
                "macOS Keychain attribute list failed",
            ));
        }
        if result.is_null() {
            return Err(StoreError::new(
                StoreErrorKind::CorruptRecord,
                "macOS Keychain returned null attribute list",
            ));
        }

        // SAFETY: `result` is non-null; `CFGetTypeID` inspects its runtime CoreFoundation type.
        let type_id = unsafe { CFGetTypeID(result) };
        let dict_type_id = CFDictionary::<CFType, CFType>::type_id();
        let array_type_id = CFArray::<*const std::ffi::c_void>::type_id();

        let mut accounts = Vec::new();
        if type_id == array_type_id {
            // SAFETY: `SecItemCopyMatching` follows the Create rule on `result`, and we verified
            // its CFTypeID equals `CFArray::type_id()`.
            let items = unsafe {
                CFArray::<*const std::ffi::c_void>::wrap_under_create_rule(result as CFArrayRef)
            };
            for elem in items.iter() {
                let raw_dict = *elem as CFTypeRef;
                if raw_dict.is_null() || unsafe { CFGetTypeID(raw_dict) } != dict_type_id {
                    continue;
                }
                if let Some(account) =
                    unsafe { extract_account_from_attrs(raw_dict as CFDictionaryRef) }
                {
                    accounts.push(account);
                }
            }
        } else if type_id == dict_type_id {
            let _guard = CfRefGuard(result);
            if let Some(account) = unsafe { extract_account_from_attrs(result as CFDictionaryRef) }
            {
                accounts.push(account);
            }
        } else {
            let _guard = CfRefGuard(result);
            return Err(StoreError::new(
                StoreErrorKind::CorruptRecord,
                "macOS Keychain returned unexpected attribute type",
            ));
        }

        accounts.sort();
        accounts.dedup();
        Ok(accounts)
    }

    /// SAFETY: `dict_ref` must be a valid non-null `CFDictionaryRef`.
    unsafe fn extract_account_from_attrs(dict_ref: CFDictionaryRef) -> Option<String> {
        let mut raw_val: *const std::ffi::c_void = std::ptr::null();
        let present = CFDictionaryGetValueIfPresent(
            dict_ref,
            kSecAttrAccount as *const std::ffi::c_void,
            &mut raw_val,
        );
        if present == 0 || raw_val.is_null() {
            return None;
        }
        let val_ref = raw_val as CFTypeRef;
        if CFGetTypeID(val_ref) != CFString::type_id() {
            return None;
        }
        let cf_str = CFString::wrap_under_get_rule(val_ref as CFStringRef);
        Some(cf_str.to_string())
    }

    pub(crate) fn keychain_delete(service: &str, account: &str) -> Result<bool, StoreError> {
        let pairs = base_query_pairs(service, account);
        let query = CFDictionary::from_CFType_pairs(&pairs);
        let status = unsafe { SecItemDelete(query.as_concrete_TypeRef()) };
        if status == errSecSuccess {
            return Ok(true);
        }
        if status == errSecItemNotFound {
            return Ok(false);
        }
        Err(map_os_status(status, "macOS Keychain delete failed"))
    }
}

#[cfg(target_os = "macos")]
pub(crate) use macos::{
    keychain_add_if_absent, keychain_delete, keychain_get, keychain_list_accounts, keychain_set,
};

#[cfg(windows)]
mod windows_dpapi {
    use super::{StoreError, StoreErrorKind, Zeroizing, MAX_SECRET_BYTES};
    use std::ptr;
    use windows_sys::Win32::Foundation::{LocalFree, HLOCAL};
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };
    use zeroize::Zeroize;

    struct LocalAllocGuard {
        ptr: *mut u8,
        len: usize,
        wipe_before_free: bool,
    }

    impl Drop for LocalAllocGuard {
        fn drop(&mut self) {
            if !self.ptr.is_null() {
                if self.wipe_before_free && self.len > 0 {
                    // SAFETY: `self.ptr` points to `self.len` valid writable bytes allocated by DPAPI.
                    let slice = unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) };
                    slice.zeroize();
                }
                // SAFETY: `self.ptr` was allocated by `CryptProtectData` / `CryptUnprotectData` via `LocalAlloc`.
                unsafe {
                    LocalFree(self.ptr as HLOCAL);
                }
            }
        }
    }

    pub(crate) fn dpapi_protect(plaintext: &[u8]) -> Result<Zeroizing<Vec<u8>>, StoreError> {
        if plaintext.len() > MAX_SECRET_BYTES {
            return Err(StoreError::new(
                StoreErrorKind::SecretTooLarge,
                "secret exceeds maximum DPAPI size",
            ));
        }
        let cb_data = u32::try_from(plaintext.len()).map_err(|_| {
            StoreError::new(
                StoreErrorKind::SecretTooLarge,
                "secret exceeds maximum DPAPI size",
            )
        })?;
        let mut empty = [0u8; 0];
        let in_blob = CRYPT_INTEGER_BLOB {
            cbData: cb_data,
            pbData: if plaintext.is_empty() {
                empty.as_mut_ptr()
            } else {
                plaintext.as_ptr() as *mut u8
            },
        };
        let mut out_blob = CRYPT_INTEGER_BLOB::default();

        // SAFETY: `in_blob` and `out_blob` are valid pointers; `CRYPTPROTECT_UI_FORBIDDEN`
        // suppresses any interactive prompt and `LocalFree` releases `out_blob.pbData`.
        let ok = unsafe {
            CryptProtectData(
                &in_blob,
                ptr::null(),
                ptr::null(),
                ptr::null_mut(),
                ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out_blob,
            )
        };
        if ok == 0 || out_blob.pbData.is_null() || out_blob.cbData == 0 {
            return Err(StoreError::new(
                StoreErrorKind::Unavailable,
                "Windows DPAPI CryptProtectData failed",
            ));
        }

        let len = out_blob.cbData as usize;
        let _guard = LocalAllocGuard {
            ptr: out_blob.pbData,
            len,
            wipe_before_free: false,
        };
        // SAFETY: `out_blob.pbData` is valid for `len` bytes until `_guard` drops.
        let slice = unsafe { std::slice::from_raw_parts(out_blob.pbData, len) };
        let mut out = Zeroizing::new(Vec::with_capacity(len));
        out.extend_from_slice(slice);
        Ok(out)
    }

    pub(crate) fn dpapi_unprotect(ciphertext: &[u8]) -> Result<Zeroizing<Vec<u8>>, StoreError> {
        if ciphertext.is_empty() {
            return Err(StoreError::new(
                StoreErrorKind::CorruptRecord,
                "DPAPI record is empty",
            ));
        }
        let cb_data = u32::try_from(ciphertext.len()).map_err(|_| {
            StoreError::new(
                StoreErrorKind::CorruptRecord,
                "DPAPI record exceeds maximum size",
            )
        })?;
        let in_blob = CRYPT_INTEGER_BLOB {
            cbData: cb_data,
            pbData: ciphertext.as_ptr() as *mut u8,
        };
        let mut out_blob = CRYPT_INTEGER_BLOB::default();

        // SAFETY: `in_blob` and `out_blob` are valid pointers; `CRYPTPROTECT_UI_FORBIDDEN`
        // suppresses prompts, and `_guard` zeroizes plaintext and calls `LocalFree`.
        let ok = unsafe {
            CryptUnprotectData(
                &in_blob,
                ptr::null_mut(),
                ptr::null(),
                ptr::null_mut(),
                ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out_blob,
            )
        };
        if ok == 0 {
            return Err(StoreError::new(
                StoreErrorKind::CorruptRecord,
                "Windows DPAPI CryptUnprotectData failed",
            ));
        }

        let len = out_blob.cbData as usize;
        let _guard = LocalAllocGuard {
            ptr: out_blob.pbData,
            len,
            wipe_before_free: true,
        };
        if len > MAX_SECRET_BYTES {
            return Err(StoreError::new(
                StoreErrorKind::SecretTooLarge,
                "DPAPI record exceeds maximum secret size",
            ));
        }
        if len == 0 {
            return Ok(Zeroizing::new(Vec::new()));
        }
        if out_blob.pbData.is_null() {
            return Err(StoreError::new(
                StoreErrorKind::CorruptRecord,
                "DPAPI returned null plaintext pointer",
            ));
        }
        // SAFETY: `out_blob.pbData` is valid for `len` bytes until `_guard` drops.
        let slice = unsafe { std::slice::from_raw_parts(out_blob.pbData, len) };
        let mut out = Zeroizing::new(Vec::with_capacity(len));
        out.extend_from_slice(slice);
        Ok(out)
    }
}

#[cfg(windows)]
pub(crate) use windows_dpapi::{dpapi_protect, dpapi_unprotect};
