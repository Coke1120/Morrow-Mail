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
        .map_err(|_| Error::new(E_FAIL, "Invalid UTF-16 path."))?
        .unwrap_or_default();
    (!text.is_empty())
        .then(|| PathBuf::from(text))
        .ok_or_else(|| Error::new(E_FAIL, "Empty dialog path."))
}

fn run_file_dialog(owner: Option<HWND>, kind: &NativeDialogKind) -> Result<NativeDialogOutcome> {
    // SAFETY: Short-lived dialog thread initializes STA COM with OLE1 DDE disabled.
    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
    let _com = (hr == S_OK || hr == S_FALSE)
        .then_some(ComGuard)
        .ok_or_else(|| Error::from_hresult(hr))?;
    let dlg: IFileDialog = if let NativeDialogKind::SaveFile { default_name, .. } = kind {
        // SAFETY: STA COM is active; `FileSaveDialog` is an in-proc system CLSID.
        let save: IFileSaveDialog =
            unsafe { CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER) }?;
        let initial = HSTRING::from(default_name.as_str());
        let opts = FILEOPENDIALOGOPTIONS(BASE_FOS | FOS_OVERWRITEPROMPT.0 | FOS_NOREADONLYRETURN.0);
        // SAFETY: `save` is valid on this STA thread and `initial` outlives `SetFileName`.
        unsafe {
            save.SetOptions(opts)
                .and_then(|()| save.SetFileName(&initial))
        }?;
        save.into()
    } else {
        // SAFETY: STA COM is active; `FileOpenDialog` is an in-proc system CLSID.
        let open: IFileOpenDialog =
            unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER) }?;
        let extra = match kind {
            NativeDialogKind::OpenMultiFiles { .. } => FOS_FILEMUSTEXIST.0 | FOS_ALLOWMULTISELECT.0,
            NativeDialogKind::OpenJsonFile => FOS_FILEMUSTEXIST.0,
            NativeDialogKind::PickFolder => FOS_PICKFOLDERS.0,
            _ => return Err(Error::new(E_FAIL, "Unexpected dialog kind.")),
        };
        // SAFETY: `open` is valid on this STA thread.
        unsafe { open.SetOptions(FILEOPENDIALOGOPTIONS(BASE_FOS | extra)) }?;
        if matches!(kind, NativeDialogKind::OpenJsonFile) {
            let filter = [COMDLG_FILTERSPEC {
                pszName: w!("JSON files (*.json)"),
                pszSpec: w!("*.json"),
            }];
            // SAFETY: `filter` contains static NUL-terminated UTF-16 literals valid across the call.
            unsafe {
                open.SetFileTypes(&filter)
                    .and_then(|()| open.SetFileTypeIndex(1))
            }?;
        }
        open.into()
    };
    // SAFETY: `dlg` is initialized on this STA thread; `owner` is valid or None.
    if let Err(err) = unsafe { dlg.Show(owner) } {
        return if err.code() == HRESULT::from_win32(ERROR_CANCELLED.0) {
            Ok(NativeDialogOutcome::Cancelled)
        } else {
            Err(err)
        };
    }
    if let NativeDialogKind::OpenMultiFiles { max_count } = kind {
        let open: IFileOpenDialog = windows::core::Interface::cast(&dlg)?;
        // SAFETY: `Show` succeeded so `GetResults` and `GetCount`/`GetItemAt` are valid.
        let (items, mut paths) = (unsafe { open.GetResults() }?, Vec::new());
        let limit = unsafe { items.GetCount() }?.min(u32::try_from(*max_count).unwrap_or(u32::MAX));
        for idx in 0..limit {
            paths.push(shell_item_path(&unsafe { items.GetItemAt(idx) }?)?);
        }
        return Ok(NativeDialogOutcome::MultiPaths(paths));
    }
    // SAFETY: `Show` succeeded so `GetResult` returns the chosen `IShellItem`.
    shell_item_path(&unsafe { dlg.GetResult() }?).map(NativeDialogOutcome::SinglePath)
}

pub fn run_native_dialog(owner_hwnd: isize, kind: &NativeDialogKind) -> NativeDialogOutcome {
    let owner = (owner_hwnd != 0).then_some(HWND(owner_hwnd as *mut core::ffi::c_void));
    if matches!(kind, NativeDialogKind::ConfirmUnsubscribe) {
        let msg = w!("Confirm to send or open the sender's unsubscribe request. Cancel leaves this message untouched.");
        let title = w!("Unsubscribe from this mailing list?");
        let flags = MB_OKCANCEL | MB_ICONQUESTION | MB_DEFBUTTON2 | MB_SETFOREGROUND;
        // SAFETY: Static UTF-16 literals with `MB_DEFBUTTON2` (Cancel default); only `IDOK` confirms.
        let choice = unsafe { MessageBoxW(owner, msg, title, flags) };
        return NativeDialogOutcome::Confirmed(choice == IDOK);
    }
    run_file_dialog(owner, kind)
        .unwrap_or_else(|err| NativeDialogOutcome::ValidationError(err.to_string()))
}

pub fn cancel_owned_dialog(owner_hwnd: isize) -> bool {
    let owner = HWND(owner_hwnd as *mut core::ffi::c_void);
    // SAFETY: `IsWindow` validates `owner` and `popup` before posting `WM_CLOSE`.
    unsafe {
        if owner_hwnd == 0 || !IsWindow(Some(owner)).as_bool() {
            return false;
        }
        let popup = GetLastActivePopup(owner);
        let ok_popup = popup != owner && !popup.0.is_null() && IsWindow(Some(popup)).as_bool();
        ok_popup && PostMessageW(Some(popup), WM_CLOSE, WPARAM(0), LPARAM(0)).is_ok()
    }
}

pub fn pump_sent_messages() {
    // SAFETY: `PM_NOREMOVE` delivers incoming cross-thread `SendMessage`s without dispatching queued loop messages.
    let _ = unsafe { PeekMessageW(&mut MSG::default(), None, 0, 0, PM_NOREMOVE) };
}
