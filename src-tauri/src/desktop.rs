use crate::envelope::AppError;
use serde::Serialize;
use uuid::Uuid;

pub(crate) const BILLING_DOCS: &str = "https://api-docs.deepseek.com/zh-cn/quick_start/pricing/";

type TextAction = Box<dyn Fn(&str) -> Result<(), AppError> + Send + Sync>;

pub(crate) struct DesktopServices {
    pub(crate) copy: TextAction,
    pub(crate) open: TextAction,
}

impl Default for DesktopServices {
    fn default() -> Self {
        Self {
            copy: Box::new(|_| Err(unavailable())),
            open: Box::new(open_external),
        }
    }
}

fn unavailable() -> AppError {
    AppError::new("STORAGE_UNAVAILABLE")
}

#[cfg(windows)]
pub(crate) fn copy_text(owner: isize, text: &str) -> Result<(), AppError> {
    use std::{ffi::c_void, mem::size_of, ptr};
    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::System::{
        DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData},
        Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE},
    };

    const CF_UNICODETEXT: u32 = 13;
    let words: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    // Clipboard ownership transfers to Windows only after SetClipboardData succeeds.
    unsafe {
        let memory = GlobalAlloc(GMEM_MOVEABLE, words.len() * size_of::<u16>());
        if memory.is_null() {
            return Err(unavailable());
        }
        let destination = GlobalLock(memory).cast::<u16>();
        if destination.is_null() {
            GlobalFree(memory);
            return Err(unavailable());
        }
        ptr::copy_nonoverlapping(words.as_ptr(), destination, words.len());
        GlobalUnlock(memory);
        if OpenClipboard(owner as *mut c_void) == 0 {
            GlobalFree(memory);
            return Err(unavailable());
        }
        let copied = EmptyClipboard() != 0 && !SetClipboardData(CF_UNICODETEXT, memory).is_null();
        CloseClipboard();
        if !copied {
            GlobalFree(memory);
            return Err(unavailable());
        }
    }
    Ok(())
}

#[cfg(windows)]
fn open_external(url: &str) -> Result<(), AppError> {
    use std::ptr;
    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};

    if url != BILLING_DOCS {
        return Err(AppError::new("PERMISSION_DENIED"));
    }
    let verb: Vec<u16> = "open\0".encode_utf16().collect();
    let url: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
    let result = unsafe {
        ShellExecuteW(
            ptr::null_mut(), verb.as_ptr(), url.as_ptr(), ptr::null(), ptr::null(), SW_SHOWNORMAL,
        )
    };
    if result as isize <= 32 {
        return Err(unavailable());
    }
    Ok(())
}

#[cfg(not(windows))]
fn open_external(_: &str) -> Result<(), AppError> {
    Err(unavailable())
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CloseRequest {
    pub(crate) request_id: String,
    pub(crate) data_epoch: String,
}

pub(crate) enum NativeClose {
    Prevent(Option<CloseRequest>),
    Permit,
}

#[derive(Default)]
pub(crate) struct CloseHandshake {
    ready: bool,
    pending: Option<CloseRequest>,
    permit: Option<String>,
}

impl CloseHandshake {
    #[cfg(test)]
    pub(crate) fn ready(&self) -> bool {
        self.ready
    }

    pub(crate) fn set_ready(&mut self, ready: bool) {
        self.ready = ready;
        if !ready {
            self.pending = None;
        }
    }

    pub(crate) fn request(&mut self, epoch: &str) -> NativeClose {
        if self.permit.take().as_deref() == Some(epoch) {
            return NativeClose::Permit;
        }
        if self.pending.as_ref().is_some_and(|p| p.data_epoch != epoch) {
            self.pending = None;
        }
        if !self.ready || self.pending.is_some() {
            return NativeClose::Prevent(None);
        }
        let request = CloseRequest {
            request_id: Uuid::new_v4().to_string(),
            data_epoch: epoch.to_owned(),
        };
        self.pending = Some(request.clone());
        NativeClose::Prevent(Some(request))
    }

    pub(crate) fn resolve(&mut self, request_id: &str, epoch: &str, allow: bool) -> Result<(), AppError> {
        if !self.pending.as_ref().is_some_and(|p| p.request_id == request_id && p.data_epoch == epoch) {
            return Err(AppError::new("STATE_CONFLICT"));
        }
        self.pending = None;
        self.permit = allow.then(|| epoch.to_owned());
        Ok(())
    }

    pub(crate) fn revoke_permit(&mut self) {
        self.permit = None;
    }

    pub(crate) fn reset(&mut self) -> Option<CloseRequest> {
        self.revoke_permit();
        self.pending.take()
    }
}
