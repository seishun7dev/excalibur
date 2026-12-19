// CPU time and memory of this process, for the stats panel. Windows only.

use std::time::Duration;

use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX};
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

/// Total CPU time (user + kernel) this process used so far.
pub fn cpu_time() -> Duration {
    let (mut created, mut exited, mut kernel, mut user) = Default::default();
    // SAFETY: four valid FILETIME out-pointers; GetCurrentProcess needs no closing.
    let ok = unsafe { GetProcessTimes(GetCurrentProcess(), &mut created, &mut exited, &mut kernel, &mut user) };
    if ok.is_err() {
        return Duration::ZERO;
    }
    // FILETIME counts 100-nanosecond steps.
    let steps = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    Duration::from_nanos((steps(kernel) + steps(user)) * 100)
}

/// Private memory in bytes (memory only this process uses).
pub fn memory_bytes() -> u64 {
    let mut counters = PROCESS_MEMORY_COUNTERS_EX {
        cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        ..Default::default()
    };
    // SAFETY: the EX struct starts with the plain struct, and cb tells Windows its real size.
    let ok = unsafe {
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&mut counters as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>(),
            counters.cb,
        )
    };
    if ok.is_err() { 0 } else { counters.PrivateUsage as u64 }
}

/// Keeps the screen and the PC on (`true`), or lets them sleep again. For the calling thread,
/// until it ends.
pub fn keep_awake(on: bool) {
    use windows::Win32::System::Power::{
        ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
    };
    let state = if on { ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED } else { ES_CONTINUOUS };
    // SAFETY: no pointers; it only sets a flag for this thread.
    unsafe { SetThreadExecutionState(state) };
}

/// Started from a terminal: print into it. Started with a double-click: there is none, and
/// nothing opens.
pub fn use_parent_terminal() {
    use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
    // SAFETY: no pointers; it fails harmlessly when there is no terminal.
    unsafe { AttachConsole(ATTACH_PARENT_PROCESS) }.ok();
}
