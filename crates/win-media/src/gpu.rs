// The one GPU device that capture and encoder share. Windows only.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE, IDXGIKeyedMutex, IDXGIResource1,
};
use windows::Win32::Media::MediaFoundation::IMFDXGIDeviceManager;
use windows::core::{Interface, PCWSTR};

/// A D3D11 device on the GPU Windows gives the app (the one that runs the screen), wrapped
/// for Media Foundation. Made once, and again after a driver restart.
pub struct Gpu {
    pub device: ID3D11Device,
    pub manager: IMFDXGIDeviceManager,
    /// The GPU's maker (PCI vendor id): the encoder must be this GPU's.
    pub vendor: u32,
}

// The device is free-threaded and multithread-protected (media_foundation::device_manager).
unsafe impl Send for Gpu {}
unsafe impl Sync for Gpu {}

impl Gpu {
    fn new() -> Result<Gpu, String> {
        crate::media_foundation::start_media_foundation()?;
        let (adapter, _, _) = crate::media_foundation::gpus()?.into_iter().next().ok_or("no GPU found")?;
        let (manager, device) = crate::media_foundation::device_manager(&adapter)?;
        // SAFETY: plain query.
        let vendor = unsafe { adapter.GetDesc1() }.map_err(|e| format!("GPU maker: {e}"))?.VendorId;
        Ok(Gpu { device, manager, vendor })
    }

    /// The graphics driver restarted (an update, a crash): this device never works again.
    pub fn lost(&self) -> bool {
        // SAFETY: plain query.
        unsafe { self.device.GetDeviceRemovedReason() }.is_err()
    }
}

/// The shared device. After a driver restart: a new one, waiting up to 10 s for the driver.
pub fn gpu() -> Result<Arc<Gpu>, String> {
    static GPU: Mutex<Option<Arc<Gpu>>> = Mutex::new(None);
    let mut current = GPU.lock().unwrap();
    if let Some(gpu) = current.as_ref().filter(|gpu| !gpu.lost()) {
        return Ok(gpu.clone());
    }
    let wait = Duration::from_secs(if current.is_some() { 10 } else { 0 });
    let began = Instant::now();
    loop {
        match Gpu::new() {
            Ok(gpu) => return Ok(current.insert(Arc::new(gpu)).clone()),
            Err(e) if began.elapsed() >= wait => return Err(e),
            Err(_) => std::thread::sleep(Duration::from_millis(500)),
        }
    }
}

/// A BGRA texture that the window draws (the video or the host's preview): its NT handle, and
/// its size in pixels.
#[derive(Clone, Copy, Debug)]
pub struct SharedPicture {
    pub handle: isize,
    /// Never used again for another texture. Windows gives a closed handle's number out again.
    pub id: u64,
    pub width: u32,
    pub height: u32,
}

/// The owner of a texture shared with the window. A keyed mutex (key 0) makes sure the window
/// never draws a half-written picture. Dropping it frees the texture once the window let go too.
pub(crate) struct Shared {
    pub texture: ID3D11Texture2D,
    mutex: IDXGIKeyedMutex,
    pub picture: SharedPicture,
}

// D3D11 device children may move between threads; the keyed mutex guards the picture.
unsafe impl Send for Shared {}

impl Shared {
    pub fn new(device: &ID3D11Device, (width, height): (u32, u32)) -> Result<Shared, String> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let err = |what: &'static str| move |e: windows::core::Error| format!("shared texture: {what}: {e}");
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: (D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0 | D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0) as u32,
        };
        // SAFETY: plain calls with a filled-in description.
        unsafe {
            let mut texture = None;
            device.CreateTexture2D(&desc, None, Some(&mut texture)).map_err(err("make"))?;
            let texture = texture.ok_or("shared texture: none made")?;
            let mutex = texture.cast().map_err(err("keyed mutex"))?;
            let resource: IDXGIResource1 = texture.cast().map_err(err("IDXGIResource1"))?;
            // Last: nothing after it can fail, so the handle always gets its owner.
            let handle = resource
                .CreateSharedHandle(None, DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0, PCWSTR::null())
                .map_err(err("handle"))?;
            let picture = SharedPicture { handle: handle.0 as isize, id: NEXT.fetch_add(1, Relaxed), width, height };
            Ok(Shared { texture, mutex, picture })
        }
    }

    /// Runs `write` while the window cannot read the texture. Waits at most `ms` for the window;
    /// false: it still draws, and nothing was written.
    pub fn write(&self, ms: u32, write: impl FnOnce() -> Result<(), String>) -> Result<bool, String> {
        // SAFETY: a plain call on a live interface. Called through the vtable: the time-out
        // (WAIT_TIMEOUT) is a success code, which the `windows` crate's Result reports as Ok.
        let code = unsafe { (Interface::vtable(&self.mutex).AcquireSync)(Interface::as_raw(&self.mutex), 0, ms) };
        if code.0 == windows::Win32::Foundation::WAIT_TIMEOUT.0 as i32 {
            return Ok(false);
        }
        if code != windows::Win32::Foundation::S_OK {
            return Err(format!("shared texture: lock: {code:?}"));
        }
        let result = write();
        // SAFETY: taken above.
        unsafe { self.mutex.ReleaseSync(0) }.ok();
        result.map(|()| true)
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        // SAFETY: we made this handle and nobody else closes it.
        unsafe { CloseHandle(HANDLE(self.picture.handle as _)) }.ok();
    }
}

/// COM on this thread (Windows' capture and audio objects need it). Repeat calls are fine.
pub fn start_com() {
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
    // SAFETY: S_FALSE ("already started") and RPC_E_CHANGED_MODE are both fine here.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
}

/// A GPU picture (NV12 from the capture). Cloning shares the same texture.
#[derive(Clone)]
pub struct Texture(pub ID3D11Texture2D);

unsafe impl Send for Texture {}

impl Texture {
    pub fn width(&self) -> u32 {
        self.desc().Width
    }

    pub fn height(&self) -> u32 {
        self.desc().Height
    }

    fn desc(&self) -> D3D11_TEXTURE2D_DESC {
        let mut desc = Default::default();
        // SAFETY: plain query.
        unsafe { self.0.GetDesc(&mut desc) };
        desc
    }
}
