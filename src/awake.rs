/// Keeps the system from sleeping while this thread lives. A locked laptop
/// with Windows sleeps in the middle of the work, and slows its card down.
#[cfg(windows)]
pub fn stay() -> bool {
    const ES_CONTINUOUS: u32 = 0x8000_0000;
    const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;
    #[link(name = "kernel32")]
    // SAFETY: it takes and returns a number, and any number is valid.
    unsafe extern "system" {
        safe fn SetThreadExecutionState(flags: u32) -> u32;
    }
    SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED) != 0
}

/// Elsewhere, nothing is asked of the system yet.
#[cfg(not(windows))]
pub fn stay() -> bool {
    true
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_system_accepts_it() {
        assert!(super::stay());
    }
}
