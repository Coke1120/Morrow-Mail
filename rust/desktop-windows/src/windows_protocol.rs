use std::path::Path;

pub const PROTOCOL_REGISTER_ERROR: &str =
    "Windows could not register Morrow Mail for local message links.";
pub const PROTOCOL_SUBKEY: &str = r"Software\Classes\morrow-message";
pub const PROTOCOL_COMMAND_SUBKEY: &str = r"Software\Classes\morrow-message\shell\open\command";
pub const PROTOCOL_DESCRIPTION: &str = "URL:Morrow Mail Local Message";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistryHive {
    CurrentUser,
    LocalMachine,
}

pub trait ProtocolRegistry {
    fn read_default_string(
        &self,
        hive: RegistryHive,
        subkey: &str,
    ) -> Result<Option<String>, String>;
    fn has_url_protocol(&self, hive: RegistryHive, subkey: &str) -> Result<bool, String>;
    fn write_protocol_handler(
        &mut self,
        protocol_subkey: &str,
        command_subkey: &str,
        description: &str,
        command: &str,
    ) -> Result<(), String>;
}

#[cfg(windows)]
pub struct Win32ProtocolRegistry;

#[cfg(windows)]
impl Win32ProtocolRegistry {
    fn root(hive: RegistryHive) -> &'static windows_registry::Key {
        match hive {
            RegistryHive::CurrentUser => windows_registry::CURRENT_USER,
            RegistryHive::LocalMachine => windows_registry::LOCAL_MACHINE,
        }
    }

    fn is_not_found(err: &windows_registry::Error) -> bool {
        // ERROR_FILE_NOT_FOUND (2) / ERROR_PATH_NOT_FOUND (3)
        let code = err.code().0 as u32;
        code == 0x8007_0002 || code == 0x8007_0003
    }
}

#[cfg(windows)]
impl ProtocolRegistry for Win32ProtocolRegistry {
    fn read_default_string(
        &self,
        hive: RegistryHive,
        subkey: &str,
    ) -> Result<Option<String>, String> {
        let key = match Self::root(hive).open(subkey) {
            Ok(key) => key,
            Err(err) if Self::is_not_found(&err) => return Ok(None),
            Err(err) => return Err(err.to_string()),
        };
        match key.get_string("") {
            Ok(value) => Ok(Some(value)),
            Err(err) if Self::is_not_found(&err) => Ok(None),
            Err(err) => Err(err.to_string()),
        }
    }

    fn has_url_protocol(&self, hive: RegistryHive, subkey: &str) -> Result<bool, String> {
        let key = match Self::root(hive).open(subkey) {
            Ok(key) => key,
            Err(err) if Self::is_not_found(&err) => return Ok(false),
            Err(err) => return Err(err.to_string()),
        };
        match key.get_string("URL Protocol") {
            Ok(_) => Ok(true),
            Err(err) if Self::is_not_found(&err) => Ok(false),
            Err(err) => Err(err.to_string()),
        }
    }

    fn write_protocol_handler(
        &mut self,
        protocol_subkey: &str,
        command_subkey: &str,
        description: &str,
        command: &str,
    ) -> Result<(), String> {
        let root_key = windows_registry::CURRENT_USER
            .create(protocol_subkey)
            .map_err(|err| err.to_string())?;
        root_key
            .set_string("", description)
            .map_err(|err| err.to_string())?;
        root_key
            .set_string("URL Protocol", "")
            .map_err(|err| err.to_string())?;
        let cmd_key = windows_registry::CURRENT_USER
            .create(command_subkey)
            .map_err(|err| err.to_string())?;
        cmd_key
            .set_string("", command)
            .map_err(|err| err.to_string())?;
        Ok(())
    }
}

fn normalize_windows_exe(raw: &str) -> String {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix(r"\\?\UNC\")
        .map(|rest| format!(r"\\{rest}"))
        .or_else(|| trimmed.strip_prefix(r"\\?\").map(str::to_owned))
        .unwrap_or_else(|| trimmed.to_owned());
    stripped.replace('/', "\\").to_ascii_lowercase()
}

pub fn parse_command_executable(command: &str) -> Option<&str> {
    let trimmed = command.trim_start();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('"') {
        let end = rest.find('"')?;
        let exe = &rest[..end];
        return (!exe.is_empty()).then_some(exe);
    }
    let end = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
    let exe = &trimmed[..end];
    (!exe.is_empty()).then_some(exe)
}

fn valid_portable_exe(path: &Path) -> bool {
    if !path.is_absolute()
        || !path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
    {
        return false;
    }
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }
    !(meta.file_type().is_symlink() || !meta.file_type().is_file())
}

/// Checks or registers `HKCU\Software\Classes\morrow-message` without overwriting any
/// existing association pointing to a different executable (aligns with `host/main.js:148-157`).
pub fn register_message_link_protocol(
    registry: &mut dyn ProtocolRegistry,
    exe_path: &Path,
    portable_exe: Option<&Path>,
) -> Result<(), &'static str> {
    let target_exe = match portable_exe {
        Some(portable) => {
            if !valid_portable_exe(portable) {
                return Err(PROTOCOL_REGISTER_ERROR);
            }
            portable
        }
        None => exe_path,
    };
    let target_norm = normalize_windows_exe(&target_exe.to_string_lossy());
    if target_norm.is_empty() {
        return Err(PROTOCOL_REGISTER_ERROR);
    }

    let hkcu_cmd = registry
        .read_default_string(RegistryHive::CurrentUser, PROTOCOL_COMMAND_SUBKEY)
        .map_err(|_| PROTOCOL_REGISTER_ERROR)?;
    if let Some(existing_cmd) = hkcu_cmd.as_deref() {
        let Some(existing_exe) = parse_command_executable(existing_cmd) else {
            return Err(PROTOCOL_REGISTER_ERROR);
        };
        if normalize_windows_exe(existing_exe) != target_norm {
            return Err(PROTOCOL_REGISTER_ERROR);
        }
        if registry
            .has_url_protocol(RegistryHive::CurrentUser, PROTOCOL_SUBKEY)
            .map_err(|_| PROTOCOL_REGISTER_ERROR)?
        {
            return Ok(());
        }
        if portable_exe.is_some() {
            return Err(PROTOCOL_REGISTER_ERROR);
        }
        let command = format!("\"{}\" \"%1\"", target_exe.display());
        return registry
            .write_protocol_handler(
                PROTOCOL_SUBKEY,
                PROTOCOL_COMMAND_SUBKEY,
                PROTOCOL_DESCRIPTION,
                &command,
            )
            .map_err(|_| PROTOCOL_REGISTER_ERROR);
    }

    // Preserve any existing HKLM (or partial HKCU) registration for an external app.
    let hklm_cmd = registry
        .read_default_string(RegistryHive::LocalMachine, PROTOCOL_COMMAND_SUBKEY)
        .map_err(|_| PROTOCOL_REGISTER_ERROR)?;
    if let Some(existing_cmd) = hklm_cmd.as_deref() {
        let Some(existing_exe) = parse_command_executable(existing_cmd) else {
            return Err(PROTOCOL_REGISTER_ERROR);
        };
        if portable_exe.is_some() || normalize_windows_exe(existing_exe) != target_norm {
            return Err(PROTOCOL_REGISTER_ERROR);
        }
    }
    if registry
        .has_url_protocol(RegistryHive::CurrentUser, PROTOCOL_SUBKEY)
        .map_err(|_| PROTOCOL_REGISTER_ERROR)?
    {
        // A partial HKCU key already exists without a matching open command.
        return Err(PROTOCOL_REGISTER_ERROR);
    }

    let command = format!("\"{}\" \"%1\"", target_exe.display());
    registry
        .write_protocol_handler(
            PROTOCOL_SUBKEY,
            PROTOCOL_COMMAND_SUBKEY,
            PROTOCOL_DESCRIPTION,
            &command,
        )
        .map_err(|_| PROTOCOL_REGISTER_ERROR)
}
