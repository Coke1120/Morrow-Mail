#![cfg(windows)]

use crate::native_shell::{NativeDialogKind, NativeDialogOutcome};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use webview2_com::Microsoft::Web::WebView2::Win32::{
    ICoreWebView2PrintSettings, ICoreWebView2_16, COREWEBVIEW2_PROCESS_FAILED_KIND,
};
use webview2_com::{PrintToPdfStreamCompletedHandler, ProcessFailedEventHandler};
use windows::core::{w, Error, Interface, Result, HRESULT, HSTRING, PWSTR};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::{Foundation::*, System::Com::*, UI::Shell::*, UI::WindowsAndMessaging::*};
use wry::WebViewExtWindows;

const BASE_FOS: u32 = FOS_FORCEFILESYSTEM.0 | FOS_NOCHANGEDIR.0 | FOS_NODEREFERENCELINKS.0
    | FOS_DONTADDTORECENT.0 | FOS_PATHMUSTEXIST.0;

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

const READER_MENU_SUBCLASS_ID: usize = 0x4D52_5044;
const IDM_SAVE_MESSAGE_PDF: usize = 0x4101;
const MAX_RECEIPT_PDF_BYTES: usize = 8 * 1024 * 1024;

// SAFETY: Installed exclusively via `SetWindowSubclass` with `dw_ref_data` pointing to a boxed callback freed on `WM_NCDESTROY`.
unsafe extern "system" fn reader_menu_subclass_proc(
    hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM, uid_subclass: usize, dw_ref_data: usize,
) -> LRESULT {
    if msg == WM_COMMAND && (wparam.0 & 0xffff) == IDM_SAVE_MESSAGE_PDF && dw_ref_data != 0 {
        let cb = unsafe { &*(dw_ref_data as *const Box<dyn Fn() + Send + 'static>) };
        cb();
        return LRESULT(0);
    }
    if msg == WM_NCDESTROY {
        let _ = unsafe { RemoveWindowSubclass(hwnd, Some(reader_menu_subclass_proc), uid_subclass) };
        if dw_ref_data != 0 {
            let _ = unsafe { Box::from_raw(dw_ref_data as *mut Box<dyn Fn() + Send + 'static>) };
        }
    }
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

pub fn install_reader_pdf_menu(hwnd: isize, on_save_pdf: Box<dyn Fn() + Send + 'static>) -> bool {
    if hwnd == 0 { return false; }
    let owner = HWND(hwnd as *mut core::ffi::c_void);
    // SAFETY: Creates a Win32 menu bar (`File -> Save message as PDF...`) and attaches it to a live Reader HWND.
    unsafe {
        let Ok(bar) = CreateMenu() else { return false; };
        let Ok(file_menu) = CreatePopupMenu() else {
            let _ = DestroyMenu(bar);
            return false;
        };
        let label = w!("Save message as PDF\u{2026}");
        if AppendMenuW(file_menu, MF_STRING, IDM_SAVE_MESSAGE_PDF, label).is_err()
            || AppendMenuW(bar, MF_POPUP, file_menu.0 as usize, w!("&File")).is_err()
        {
            let _ = DestroyMenu(file_menu);
            let _ = DestroyMenu(bar);
            return false;
        }
        let mut before = RECT::default();
        let had_before = GetClientRect(owner, &mut before).is_ok();
        if SetMenu(owner, Some(bar)).is_err() {
            let _ = DestroyMenu(bar);
            return false;
        }
        let raw_cb = Box::into_raw(Box::new(on_save_pdf)) as usize;
        if !SetWindowSubclass(owner, Some(reader_menu_subclass_proc), READER_MENU_SUBCLASS_ID, raw_cb).as_bool() {
            let _ = Box::from_raw(raw_cb as *mut Box<dyn Fn() + Send + 'static>);
            let _ = SetMenu(owner, None);
            let _ = DestroyMenu(bar);
            return false;
        }
        let _ = DrawMenuBar(owner);
        let (mut after, mut win) = (RECT::default(), RECT::default());
        if had_before && GetClientRect(owner, &mut after).is_ok() {
            let delta = (before.bottom - before.top) - (after.bottom - after.top);
            if delta > 0 && GetWindowRect(owner, &mut win).is_ok() {
                let flags = SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE;
                let _ = SetWindowPos(owner, None, 0, 0, win.right - win.left, (win.bottom - win.top) + delta, flags);
            }
        }
        true
    }
}

pub fn attach_process_failed_handler(
    webview: &wry::WebView,
    on_failed: Box<dyn Fn(i32) + Send + 'static>,
) -> bool {
    let core = webview.webview();
    let handler = ProcessFailedEventHandler::create(Box::new(move |_sender, args| {
        let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
        if let Some(args) = args {
            // SAFETY: `args` is a valid COM event-args pointer during the callback.
            let _ = unsafe { args.ProcessFailedKind(&mut kind) };
        }
        on_failed(kind.0);
        Ok(())
    }));
    let mut token: i64 = 0;
    // SAFETY: `core` is a valid `ICoreWebView2` on the STA UI thread; `token` is a valid out-pointer.
    unsafe { core.add_ProcessFailed(&handler, &mut token) }.is_ok()
}

pub fn print_webview_to_pdf_bytes(
    webview: &wry::WebView,
    on_complete: Box<dyn FnOnce(std::result::Result<Vec<u8>, String>) + Send + 'static>,
) {
    let core = webview.webview();
    let Ok(wv16) = core.cast::<ICoreWebView2_16>() else {
        on_complete(Err("WebView2 runtime does not support PDF printing.".to_owned()));
        return;
    };
    let slot = Arc::new(Mutex::new(Some(on_complete)));
    let cb_slot = Arc::clone(&slot);
    let handler = PrintToPdfStreamCompletedHandler::create(Box::new(move |status, stream| {
        let outcome = match (status, stream) {
            (Ok(()), Some(stream)) => {
                let mut out = Vec::new();
                let mut buf = [0u8; 16384];
                loop {
                    let mut read: u32 = 0;
                    // SAFETY: `stream` is valid for this callback; `buf` and `read` are valid pointers.
                    let hr = unsafe { stream.Read(buf.as_mut_ptr().cast(), buf.len() as u32, Some(&mut read)) };
                    if hr.is_err() || (read as usize) > buf.len() {
                        break Err("Could not read generated PDF stream.".to_owned());
                    }
                    if read == 0 {
                        break if out.is_empty() { Err("Generated PDF was empty.".to_owned()) } else { Ok(out) };
                    }
                    if out.len().saturating_add(read as usize) > MAX_RECEIPT_PDF_BYTES {
                        break Err("Generated PDF exceeds the 8 MiB limit.".to_owned());
                    }
                    out.extend_from_slice(&buf[..read as usize]);
                }
            }
            (Err(err), _) => Err(err.to_string()),
            (Ok(()), None) => Err("PDF stream unavailable.".to_owned()),
        };
        if let Some(done) = cb_slot.lock().ok().and_then(|mut guard| guard.take()) {
            done(outcome);
        }
        Ok(())
    }));
    // SAFETY: `wv16` is a valid `ICoreWebView2_16` on the STA UI thread.
    if let Err(err) = unsafe { wv16.PrintToPdfStream(None::<&ICoreWebView2PrintSettings>, &handler) } {
        if let Some(done) = slot.lock().ok().and_then(|mut guard| guard.take()) {
            done(Err(err.to_string()));
        }
    }
}
