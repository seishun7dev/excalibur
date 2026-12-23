// Sound of the PC (WASAPI loopback of the default speakers) or of one program (process
// loopback, which newer Windows versions have). Windows only.
//
// Windows converts the sound to 48 kHz, 16-bit stereo for us (the format the Mac sends too).
// While nothing plays, Windows sends nothing: we send silence instead, so the stream keeps
// its timing.

use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0};
use windows::Win32::System::Com::{BLOB, CLSCTX_ALL, CoCreateInstance, CoTaskMemFree, STGM_READ};
use windows::Win32::System::Threading::CreateEventW;
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{Interface, Owned, Ref, implement};

pub const RATE: u32 = 48_000;
pub const CHANNELS: u32 = 2;

/// Whose sound.
#[derive(Clone, Copy)]
pub enum Of {
    All,
    /// This process and the ones it started.
    Program(u32),
    /// All but this process and the ones it started.
    AllBut(u32),
}

/// A running sound capture. Dropping it stops it.
pub struct Loopback {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Loopback {
    /// Starts it.
    /// `out` gets the samples (left and right in turn), about every 10 ms.
    pub fn start(of: Of, out: impl Fn(Vec<i16>) + Send + 'static) -> Result<Loopback, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = channel();
        let stopping = stop.clone();
        let thread = std::thread::spawn(move || {
            crate::gpu::start_com();
            // SAFETY: COM objects made and used on this thread only.
            let capture = unsafe { open(of, &stopping) };
            let mut source = match capture {
                Ok(source) => {
                    ready_tx.send(Ok(())).ok();
                    Some(source)
                }
                Err(e) => {
                    ready_tx.send(Err(e)).ok();
                    return;
                }
            };
            let started = Instant::now();
            let mut checked = started;
            let mut sent: u64 = 0; // frames (one left + right pair each)
            while !stopping.load(Relaxed) {
                std::thread::sleep(Duration::from_millis(10));
                // Once a second: other default speakers (headphones in or out), or the old ones
                // are gone? Open the ones in use now. Windows does it itself for `Program` and `AllBut`.
                if checked.elapsed() >= Duration::from_secs(1) {
                    checked = Instant::now();
                    // SAFETY: COM objects made and used on this thread only.
                    let now = match of {
                        Of::All => unsafe { default_speakers() }.map(|(_, id)| id).ok(),
                        _ => Some(String::new()),
                    };
                    if now.is_some() && now != source.as_ref().map(|s| s.id.clone()) {
                        source = unsafe { open(of, &stopping) }.map_err(|e| eprintln!("{e}")).ok();
                    }
                }
                if let Some(Source { capture, .. }) = &source {
                    // SAFETY: reading our own capture buffer as WASAPI documents it.
                    match unsafe { read(capture) } {
                        Ok(pieces) => {
                            for samples in pieces {
                                sent += samples.len() as u64 / u64::from(CHANNELS);
                                out(samples);
                            }
                        }
                        Err(_) => source = None, // unplugged or changed: opened again above
                    }
                }
                // Nothing playing: fill up with silence to 10 ms behind the clock.
                let due = started.elapsed().as_micros() as u64 * u64::from(RATE) / 1_000_000;
                let slack = u64::from(RATE) / 100;
                if due > sent + 2 * slack {
                    let frames = due - slack - sent;
                    sent += frames;
                    out(vec![0; (frames * u64::from(CHANNELS)) as usize]);
                }
            }
        });
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Loopback { stop, thread: Some(thread) }),
            Ok(Err(e)) => Err(e),
            Err(_) => Err("sound capture thread ended".into()),
        }
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        if let Some(thread) = self.thread.take() {
            thread.join().ok();
        }
    }
}

/// An open loopback. Dropping it stops it.
struct Source {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    /// The speakers' id; empty for `Program` and `AllBut`.
    id: String,
    /// Windows signals it when sound is ready. Process loopback wants one; we look every 10 ms.
    _ready: Option<Owned<HANDLE>>,
}

impl Drop for Source {
    fn drop(&mut self) {
        // SAFETY: stops our own stream.
        unsafe { self.client.Stop() }.ok();
    }
}

/// All the sound that is ready.
unsafe fn read(capture: &IAudioCaptureClient) -> windows::core::Result<Vec<Vec<i16>>> {
    let mut pieces = Vec::new();
    unsafe {
        while capture.GetNextPacketSize()? > 0 {
            let mut data = std::ptr::null_mut();
            let (mut frames, mut flags) = (0u32, 0u32);
            capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
            let count = (frames * CHANNELS) as usize;
            pieces.push(if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                vec![0; count]
            } else {
                std::slice::from_raw_parts(data as *const i16, count).to_vec()
            });
            capture.ReleaseBuffer(frames)?;
        }
    }
    Ok(pieces)
}

/// The speakers Windows plays on now, and their id.
unsafe fn default_speakers() -> windows::core::Result<(IMMDevice, String)> {
    unsafe { default_device(eRender) }
}

unsafe fn default_device(flow: EDataFlow) -> windows::core::Result<(IMMDevice, String)> {
    unsafe {
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = devices.GetDefaultAudioEndpoint(flow, eConsole)?;
        let id = id(&device)?;
        Ok((device, id))
    }
}

/// The id of the device Windows uses (empty: none), and the id and name of each one: speakers and
/// headphones, or (`input`) microphones.
pub fn devices(input: bool) -> (String, Vec<(String, String)>) {
    crate::gpu::start_com();
    let flow = if input { eCapture } else { eRender };
    // SAFETY: COM objects made and used on this thread only.
    unsafe { (default_device(flow).map(|(_, id)| id).unwrap_or_default(), all_devices(flow).unwrap_or_default()) }
}

unsafe fn all_devices(flow: EDataFlow) -> windows::core::Result<Vec<(String, String)>> {
    unsafe {
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let devices = devices.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)?;
        (0..devices.GetCount()?)
            .map(|n| {
                let device = devices.Item(n)?;
                let name = device.OpenPropertyStore(STGM_READ)?.GetValue(&PKEY_Device_FriendlyName)?;
                Ok((id(&device)?, name.to_string()))
            })
            .collect()
    }
}

unsafe fn id(device: &IMMDevice) -> windows::core::Result<String> {
    unsafe {
        let text = device.GetId()?;
        let id = text.to_string().unwrap_or_default();
        CoTaskMemFree(Some(text.0 as *const _));
        Ok(id)
    }
}

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Activated(Sender<()>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(&self, _: Ref<IActivateAudioInterfaceAsyncOperation>) -> windows::core::Result<()> {
        self.0.send(()).ok();
        Ok(())
    }
}

/// A client for the sound of `process` and the ones it started, or of all others.
unsafe fn program_client(process: u32, mode: PROCESS_LOOPBACK_MODE, stopping: &AtomicBool) -> Result<IAudioClient, String> {
    let err = |e: windows::core::Error| format!("Windows cannot record the sound of one app here. Choose System audio. ({e})");
    // On the heap: if Windows never answers, they stay there for it (see below).
    let params = Box::into_raw(Box::new(AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: process,
                ProcessLoopbackMode: mode,
            },
        },
    }));
    let blob = BLOB { cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32, pBlobData: params.cast() };
    // ManuallyDrop: PROPVARIANT's own drop would free `params` the wrong way.
    let value = Box::into_raw(Box::new(ManuallyDrop::new(PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_BLOB,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: PROPVARIANT_0_0_0 { blob },
            }),
        },
    })));
    let (done, wait) = channel();
    let handler: IActivateAudioInterfaceCompletionHandler = Activated(done).into();
    // SAFETY: `value` and `params` live until the activation is done, and are freed once, here.
    unsafe {
        let operation = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&raw const *value as *const PROPVARIANT), // ManuallyDrop has the same layout
            &handler,
        );
        // The window waits for this: at most 3 s, and not after a stop. No answer: Windows may
        // still read the two (about 50 bytes), so they are not freed.
        let answered = || (0..60).any(|_| !stopping.load(Relaxed) && wait.recv_timeout(Duration::from_millis(50)).is_ok());
        if operation.is_ok() && !answered() {
            return Err("Windows did not answer for this app's sound. Choose System audio.".into());
        }
        drop(Box::from_raw(value));
        drop(Box::from_raw(params));
        let operation = operation.map_err(err)?;
        let (mut result, mut client) = (Default::default(), None);
        operation.GetActivateResult(&mut result, &mut client).map_err(err)?;
        result.ok().map_err(err)?;
        client.ok_or("sound: no client")?.cast().map_err(err)
    }
}

unsafe fn open(of: Of, stopping: &AtomicBool) -> Result<Source, String> {
    let err = |what: &'static str| move |e: windows::core::Error| format!("sound: {what}: {e}");
    unsafe {
        let (client, id): (IAudioClient, _) = match of {
            Of::Program(process) => (program_client(process, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE, stopping)?, String::new()),
            Of::AllBut(process) => (program_client(process, PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE, stopping)?, String::new()),
            Of::All => {
                let (speakers, id) = default_speakers().map_err(err("default speakers"))?;
                (speakers.Activate(CLSCTX_ALL, None).map_err(err("audio client"))?, id)
            }
        };
        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: CHANNELS as u16,
            nSamplesPerSec: RATE,
            nAvgBytesPerSec: RATE * CHANNELS * 2,
            nBlockAlign: (CHANNELS * 2) as u16,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        let mut flags = AUDCLNT_STREAMFLAGS_LOOPBACK
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        if !matches!(of, Of::All) {
            flags |= AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
        }
        // 200 ms of room, in 100 ns units.
        client
            .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 2_000_000, 0, &format, None)
            .map_err(err("open for loopback"))?;
        let ready = match of {
            Of::All => None,
            _ => {
                let event = Owned::new(CreateEventW(None, false, false, None).map_err(err("event"))?);
                client.SetEventHandle(*event).map_err(err("event"))?;
                Some(event)
            }
        };
        let capture: IAudioCaptureClient = client.GetService().map_err(err("capture client"))?;
        client.Start().map_err(err("start"))?;
        Ok(Source { client, capture, id, _ready: ready })
    }
}
