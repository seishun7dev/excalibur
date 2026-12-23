// The speakers and microphones of this computer: which ones there are, which ones we use, and when
// that changes (headphones in or out, a choice in the system's settings or in ours).
//
// The engine picks its device once, when it opens it. On a Mac it follows by itself only while the
// old device is still there; on Windows it does not follow.

use std::sync::Mutex;
use std::time::Duration;

use libwebrtc::peer_connection_factory::native::PeerConnectionFactoryExt;
use libwebrtc::prelude::PeerConnectionFactory;
use tokio::sync::mpsc;

/// The devices of one direction.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct Devices {
    /// The one we use (its id): our choice, or the system's. Empty: none.
    pub used: String,
    /// It is our choice: it stays when the system changes to another one.
    pub chosen: bool,
    /// Id and name.
    pub all: Vec<(String, String)>,
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct Both {
    pub output: Devices,
    pub input: Devices,
}

/// Our choice for output and input (ids). Empty: the same as the computer.
static CHOSEN: Mutex<[String; 2]> = Mutex::new([String::new(), String::new()]);

/// `changes` tells it when the device is there.
pub fn choose(output: &str, input: &str) {
    *CHOSEN.lock().unwrap() = [output.into(), input.into()];
}

/// The system's own device, and all of them.
#[cfg(target_os = "macos")]
fn system(input: bool) -> (String, Vec<(String, String)>) {
    use objc2_core_foundation::{CFRetained, CFString};
    use std::ptr::{NonNull, null, null_mut};
    #[repr(C)]
    struct Address {
        selector: u32,
        scope: u32,
        element: u32,
    }
    #[link(name = "CoreAudio", kind = "framework")]
    unsafe extern "C" {
        fn AudioObjectGetPropertyDataSize(object: u32, address: *const Address, extra_size: u32, extra: *const u8, size: *mut u32) -> i32;
        fn AudioObjectGetPropertyData(object: u32, address: *const Address, extra_size: u32, extra: *const u8, size: *mut u32, data: *mut u8) -> i32;
    }
    let address = |selector: &[u8; 4], scope: &[u8; 4]| Address { selector: u32::from_be_bytes(*selector), scope: u32::from_be_bytes(*scope), element: 0 };
    let numbers = |selector: &[u8; 4]| {
        let address = address(selector, b"glob");
        let mut size = 0;
        // SAFETY: asks the system object (1) for its numbers; `numbers` has room for `size` bytes.
        unsafe {
            AudioObjectGetPropertyDataSize(1, &address, 0, null(), &mut size);
            let mut numbers = vec![0u32; size as usize / 4];
            AudioObjectGetPropertyData(1, &address, 0, null(), &mut size, numbers.as_mut_ptr().cast());
            numbers.truncate(size as usize / 4); // one may have gone meanwhile
            numbers
        }
    };
    let text = |device: u32, selector: &[u8; 4]| {
        let (mut text, mut size) = (null_mut::<CFString>(), size_of::<*mut CFString>() as u32);
        // SAFETY: the system writes one string pointer, which is ours to release.
        unsafe {
            AudioObjectGetPropertyData(device, &address(selector, b"glob"), 0, null(), &mut size, (&raw mut text).cast());
            NonNull::new(text).map(|text| CFRetained::from_raw(text).to_string()).unwrap_or_default()
        }
    };
    let plays_or_records = |device: &u32| {
        let mut size = 0;
        // SAFETY: only asks how many streams it has in this direction.
        unsafe { AudioObjectGetPropertyDataSize(*device, &address(b"stm#", if input { b"inpt" } else { b"outp" }), 0, null(), &mut size) };
        size > 0
    };
    let used = numbers(if input { b"dIn " } else { b"dOut" }).first().filter(|&&id| id != 0).map(|&id| text(id, b"uid ")).unwrap_or_default();
    (used, numbers(b"dev#").into_iter().filter(plays_or_records).map(|id| (text(id, b"uid "), text(id, b"lnam"))).collect())
}

#[cfg(windows)]
use win_media::audio::devices as system;

fn now() -> Both {
    let chosen = CHOSEN.lock().unwrap().clone();
    let devices = |input: bool| {
        let (used, all) = system(input);
        let ours = all.iter().map(|(id, _)| id).find(|id| **id == chosen[usize::from(input)]).cloned();
        Devices { chosen: ours.is_some(), used: ours.unwrap_or(used), all }
    };
    Both { output: devices(false), input: devices(true) }
}

/// Tells this engine which device to open next. Call it while the device is closed, each time: the
/// engine counts the devices, and the numbers change when one comes or goes.
pub fn pick(factory: &PeerConnectionFactory, input: bool) {
    /// Our patch in adm_proxy.cpp: the same as the computer.
    const SYSTEM: u16 = u16::MAX;
    let chosen = CHOSEN.lock().unwrap()[usize::from(input)].clone();
    let at = if chosen.is_empty() { None } else { system(input).1.iter().position(|(id, _)| *id == chosen) };
    // On a Mac the engine's list has the system's own device in front.
    let number = at.map_or(SYSTEM, |at| at as u16 + u16::from(cfg!(target_os = "macos")));
    let taken = if input { factory.set_recording_device(number) } else { factory.set_playout_device(number) };
    if !taken {
        eprintln!("sound device {number} (input: {input}) was not taken");
    }
}

/// The devices now, and again after each change: once the new ones stay for half a second, or at
/// once after a choice of ours.
pub fn changes() -> mpsc::UnboundedReceiver<Both> {
    let (changed, changes) = mpsc::unbounded_channel();
    // Its own thread: the system can take a while to answer.
    std::thread::spawn(move || {
        let mut told = now();
        let (mut last, mut chosen) = (told.clone(), CHOSEN.lock().unwrap().clone());
        changed.send(told.clone()).ok();
        while !changed.is_closed() {
            std::thread::sleep(Duration::from_millis(500));
            let new = now();
            let choice = CHOSEN.lock().unwrap().clone();
            if new != told && (new == last || choice != chosen) {
                told = new.clone();
                changed.send(new.clone()).ok();
            }
            (last, chosen) = (new, choice);
        }
    });
    changes
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A second device, only for this process: two in one, with a name that is not plain ASCII.
    #[cfg(target_os = "macos")]
    fn add_device() {
        use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSObject, NSString};
        #[link(name = "CoreAudio", kind = "framework")]
        unsafe extern "C" {
            fn AudioHardwareCreateAggregateDevice(what: *const NSDictionary<NSString, NSObject>, id: *mut u32) -> i32;
        }
        let text = |text: &str| objc2::rc::Retained::into_super(NSString::from_str(text));
        let part = NSDictionary::from_retained_objects(&[&*NSString::from_str("uid")], &[text("BuiltInSpeakerDevice")]);
        let parts = NSArray::from_retained_slice(&[part]);
        let keys = ["uid", "name", "private", "subdevices"].map(NSString::from_str);
        let private = objc2::rc::Retained::into_super(objc2::rc::Retained::into_super(NSNumber::new_i32(1)));
        let what = NSDictionary::from_retained_objects(&keys.each_ref().map(|key| &**key), &[text("test-device"), text("Zoë’s speakers"), private, objc2::rc::Retained::into_super(parts)]);
        let mut id = 0;
        // SAFETY: a dictionary as the call wants it; the device goes when the process ends.
        assert_eq!(unsafe { AudioHardwareCreateAggregateDevice(&*what, &mut id) }, 0);
        std::thread::sleep(Duration::from_millis(300));
    }

    /// Our list has the engine's order, so `pick` picks what the user chose.
    #[test]
    #[ignore = "needs a sound device"]
    fn the_engine_counts_as_we_do() {
        #[cfg(target_os = "macos")]
        add_device();
        let factory = PeerConnectionFactory::default();
        assert!(factory.acquire_platform_adm());
        let first = u16::from(cfg!(target_os = "macos"));
        let started = std::time::Instant::now();
        let both = now();
        println!("{both:#?} in {:?}", started.elapsed());
        for (input, devices) in [(false, both.output), (true, both.input)] {
            let count = if input { factory.recording_devices() } else { factory.playout_devices() } as u16;
            let names: Vec<String> = (0..count).map(|n| if input { factory.recording_device_name(n) } else { factory.playout_device_name(n) }).collect();
            println!("engine: {names:?}");
            assert!(devices.all.iter().any(|(id, _)| *id == devices.used));
            assert_eq!(names[first as usize..], devices.all.iter().map(|(_, name)| name.clone()).collect::<Vec<_>>());
        }
        factory.release_platform_adm();
    }
}
