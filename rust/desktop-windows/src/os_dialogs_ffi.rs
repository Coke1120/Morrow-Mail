#![cfg(windows)]

use crate::native_shell::{NativeDialogKind, NativeDialogOutcome};
use std::path::PathBuf;
use windows::core::{w, Error, Result, HRESULT, HSTRING, PWSTR};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::{Foundation::*, System::Com::*, UI::Shell::*, UI::WindowsAndMessaging::*};

const BASE_FOS: u32 = FOS_FORCEFILESYSTEM.0
    | FOS_NOCHANGEDIR.0
    | FOS_NODEREFERENCELINKS.0
    | FOS_DONTADDTORECENT.0
    | FOS_PATHMUSTEXIST.0;

struct ComGuard;
impl Drop for ComGuard {
    fn drop(&mut self) {
        // SAFETY: Balances a successful `CoInitializeEx` (`S_OK` / `S_FALSE`) on this thread.
        unsafe { CoUninitialize() };
    }
}

fn init_sta_com() -> Result<ComGuard> {
    // SAFETY: Short-lived dialog thread initializes STA COM with OLE1 DDE disabled.
    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
    (hr == S_OK || hr == S_FALSE)
        .then_some(ComGuard)
        .ok_or_else(|| Error::from_hresult(hr))
}

struct CoTaskMemStr(PWSTR);
impl Drop for CoTaskMemStr {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Releases a COM string allocated by `IShellItem::GetDisplayName`.
            unsafe { CoTaskMemFree(Some(self.0.as_ptr().cast())) };
        }
    }
}

fn shell_item_path(item: &IShellItem) -> Result<PathBuf> {
    // SAFETY: `item` is valid; `CoTaskMemStr` frees the returned COM task string.
    let guard = CoTaskMemStr(unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) }?);
    // SAFETY: Non-null `guard.0` is a NUL-terminated UTF-16 string from `GetDisplayName`.
    let text = (!guard.0.is_null())
        .then(|| unsafe { guard.0.to_string() })
        .transpose()
        .map_err(|_| Error::new(E_FAIL, "Dialog returned an invalid UTF-16 path."))?
        .unwrap_or_default();
    (!text.is_empty())
        .then(|| PathBuf::from(text))
        .ok_or_else(|| Error::new(E_FAIL, "Dialog returned an empty filesystem path."))
}

fn show_dialog(dialog: &IFileDialog, owner: Option<HWND>) -> Result<bool> {
    // SAFETY: `dialog` is initialized on this STA thread; `owner` is valid or None.
    match unsafe { dialog.Show(owner) } {
        Ok(()) => Ok(true),
        Err(err) if err.code() == HRESULT::from_win32(ERROR_CANCELLED.0) => Ok(false),
        Err(err) => Err(err),
    }
}

fn single_result(dialog: &IFileDialog, owner: Option<HWND>) -> Result<NativeDialogOutcome> {
    if !show_dialog(dialog, owner)? {
        return Ok(NativeDialogOutcome::Cancelled);
    }
    // SAFETY: `Show` succeeded so `GetResult` returns the chosen `IShellItem`.
    let item = unsafe { dialog.GetResult() }?;
    Ok(NativeDialogOutcome::SinglePath(shell_item_path(&item)?))
}

fn run_file_dialog(owner: Option<HWND>, kind: &NativeDialogKind) -> Result<NativeDialogOutcome> {
    let _com = init_sta_com()?;
    if let NativeDialogKind::SaveFile { default_name, .. } = kind {
        // SAFETY: STA COM is active; `FileSaveDialog` is an in-proc system CLSID.
        let dlg: IFileSaveDialog =
            unsafe { CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER) }?;
        let initial = HSTRING::from(default_name.as_str());
        let opts = FILEOPENDIALOGOPTIONS(BASE_FOS | FOS_OVERWRITEPROMPT.0 | FOS_NOREADONLYRETURN.0);
        // SAFETY: `dlg` is valid on this STA thread and `initial` outlives `SetFileName`.
        unsafe {
            dlg.SetOptions(opts)
                .and_then(|()| dlg.SetFileName(&initial))
        }?;
        return single_result(&dlg, owner);
    }
    // SAFETY: STA COM is active; `FileOpenDialog` is an in-proc system CLSID.
    let dlg: IFileOpenDialog =
        unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER) }?;
    let extra = match kind {
        NativeDialogKind::OpenMultiFiles { .. } => FOS_FILEMUSTEXIST.0 | FOS_ALLOWMULTISELECT.0,
        NativeDialogKind::OpenJsonFile => FOS_FILEMUSTEXIST.0,
        NativeDialogKind::PickFolder => FOS_PICKFOLDERS.0,
        _ => return Err(Error::new(E_FAIL, "Unexpected dialog kind.")),
    };
    // SAFETY: `dlg` is valid on this STA thread.
    unsafe { dlg.SetOptions(FILEOPENDIALOGOPTIONS(BASE_FOS | extra)) }?;
    if matches!(kind, NativeDialogKind::OpenJsonFile) {
        let filter = [COMDLG_FILTERSPEC {
            pszName: w!("JSON files (*.json)"),
            pszSpec: w!("*.json"),
        }];
        // SAFETY: `filter` contains static NUL-terminated UTF-16 literals valid across the call.
        unsafe {
            dlg.SetFileTypes(&filter)
                .and_then(|()| dlg.SetFileTypeIndex(1))
        }?;
    }
    let NativeDialogKind::OpenMultiFiles { max_count } = kind else {
        return single_result(&dlg, owner);
    };
    if !show_dialog(&dlg, owner)? {
        return Ok(NativeDialogOutcome::Cancelled);
    }
    // SAFETY: `Show` succeeded so `GetResults` returns selected shell items.
    let items = unsafe { dlg.GetResults() }?;
    // SAFETY: `items` is a valid `IShellItemArray`.
    let limit = unsafe { items.GetCount() }?.min(u32::try_from(*max_count).unwrap_or(u32::MAX));
    let mut paths = Vec::with_capacity(limit as usize);
    for idx in 0..limit {
        // SAFETY: `idx < count`.
        let item = unsafe { items.GetItemAt(idx) }?;
        paths.push(shell_item_path(&item)?);
    }
    Ok(NativeDialogOutcome::MultiPaths(paths))
}

pub fn run_native_dialog(owner_hwnd: isize, kind: &NativeDialogKind) -> NativeDialogOutcome {
    let owner = (owner_hwnd != 0).then_some(HWND(owner_hwnd as *mut core::ffi::c_void));
    if matches!(kind, NativeDialogKind::ConfirmUnsubscribe) {
        // SAFETY: Static UTF-16 literals with `MB_DEFBUTTON2` (Cancel default); only `IDOK` confirms.
        let choice = unsafe {
            MessageBoxW(
                owner,
                w!("Confirm to send or open the sender's unsubscribe request. Cancel leaves this message untouched."),
                w!("Unsubscribe from this mailing list?"),
                MB_OKCANCEL | MB_ICONQUESTION | MB_DEFBUTTON2 | MB_SETFOREGROUND,
            )
        };
        return NativeDialogOutcome::Confirmed(choice == IDOK);
    }
    run_file_dialog(owner, kind)
        .unwrap_or_else(|err| NativeDialogOutcome::ValidationError(err.to_string()))
}
