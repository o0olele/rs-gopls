use std::os::windows::io::RawHandle;

const THREAD_POWER_THROTTLING: u32 = 3;
const THREAD_POWER_THROTTLING_CURRENT_VERSION: u32 = 1;
const THREAD_POWER_THROTTLING_EXECUTION_SPEED: u32 = 1;

#[repr(C)]
struct ThreadPowerThrottling {
    version: u32,
    control_mask: u32,
    state_mask: u32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentThread() -> RawHandle;
    fn SetThreadInformation(
        thread: RawHandle,
        information_class: u32,
        information: *const ThreadPowerThrottling,
        size: u32,
    ) -> i32;
}

pub(super) fn prefer_responsive_execution() {
    let info = ThreadPowerThrottling {
        version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
        control_mask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
        state_mask: 0,
    };
    // SAFETY: The current thread pseudo-handle is valid for this call. The
    // information buffer has the layout and size required by the class.
    unsafe {
        SetThreadInformation(
            GetCurrentThread(),
            THREAD_POWER_THROTTLING,
            &info,
            size_of::<ThreadPowerThrottling>() as u32,
        );
    }
}
