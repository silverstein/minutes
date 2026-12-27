//! The default communications device, which cpal cannot name.

use windows::Win32::Foundation::{ERROR_NOT_FOUND, RPC_E_CHANGED_MODE};
use windows::Win32::Media::Audio::{
    eCommunications, eRender, IMMDeviceEnumerator, MMDeviceEnumerator,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_APARTMENTTHREADED,
};

/// The endpoint id of the output that Windows gives to call apps, or `None` when
/// there is no output device.
pub(super) fn communications_output_id() -> windows::core::Result<Option<String>> {
    let _com = ComThread::enter()?;
    // SAFETY: COM is initialized on this thread until `_com` drops, and every COM
    // object below is released before that. `GetId` returns a string that the
    // caller owns, and it is freed once.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = match enumerator.GetDefaultAudioEndpoint(eRender, eCommunications) {
            Ok(device) => device,
            Err(error) if error.code() == ERROR_NOT_FOUND.to_hresult() => return Ok(None),
            Err(error) => return Err(error),
        };
        let id = device.GetId()?;
        let text = id.to_string();
        CoTaskMemFree(Some(id.as_ptr().cast_const().cast()));
        Ok(Some(text?))
    }
}

/// COM on this thread. It uses the same apartment type as cpal, so the order in
/// which the two start does not matter.
struct ComThread {
    owned: bool,
}

impl ComThread {
    fn enter() -> windows::core::Result<Self> {
        // SAFETY: a plain call, balanced in `drop` when it took a reference.
        let result = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if result == RPC_E_CHANGED_MODE {
            // The thread has COM already, in the other apartment type.
            return Ok(Self { owned: false });
        }
        result.ok()?;
        Ok(Self { owned: true })
    }
}

impl Drop for ComThread {
    fn drop(&mut self) {
        if self.owned {
            // SAFETY: balances the successful `CoInitializeEx` of this value.
            unsafe { CoUninitialize() };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// CI has no audio device, and then the answer is `None`. Either way the
    /// query must work, on a fresh thread and again on the same one.
    #[test]
    fn the_communications_device_can_be_asked_for_on_any_thread() {
        std::thread::spawn(|| {
            let first = communications_output_id().unwrap();
            assert_eq!(communications_output_id().unwrap(), first);
        })
        .join()
        .unwrap();
    }
}
