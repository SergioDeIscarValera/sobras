//! When a machine should leave its power to whoever owns it.

/// Why this machine wants no more work for now, if there is a reason.
pub fn reason(on_battery: bool, when_used: bool) -> Option<&'static str> {
    if !on_battery && is_on_battery() {
        return Some("it runs on battery");
    }
    if !when_used && is_used() {
        return Some("somebody is using it");
    }
    None
}

/// Off the mains, and with a battery of its own. When in doubt, it is not.
#[cfg(target_os = "linux")]
fn is_on_battery() -> bool {
    is_on_battery_in(std::path::Path::new("/sys/class/power_supply"))
}

#[cfg(target_os = "linux")]
fn is_on_battery_in(folder: &std::path::Path) -> bool {
    let Ok(supplies) = std::fs::read_dir(folder) else { return false };
    let read = |path: std::path::PathBuf| std::fs::read_to_string(path).unwrap_or_default();
    let (mut mains, mut discharging) = (false, false);
    for supply in supplies.flatten().map(|entry| entry.path()) {
        match read(supply.join("type")).trim() {
            "Battery" => {
                // A mouse has a battery too, and it says that it is of a device.
                let own = read(supply.join("scope")).trim() != "Device";
                discharging |= own && read(supply.join("status")).trim() == "Discharging";
            }
            _ => mains |= read(supply.join("online")).trim() == "1",
        }
    }
    discharging && !mains
}

/// The session manager knows when the last key was pressed.
#[cfg(target_os = "linux")]
pub fn is_used() -> bool {
    let manager = ["org.freedesktop.login1", "/org/freedesktop/login1"];
    std::process::Command::new("busctl")
        .args([
            "get-property",
            manager[0],
            manager[1],
            "org.freedesktop.login1.Manager",
            "IdleHint",
        ])
        .output()
        .is_ok_and(|answer| answer.stdout.starts_with(b"b false"))
}

#[cfg(windows)]
fn is_on_battery() -> bool {
    use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    let mut status = SYSTEM_POWER_STATUS::default();
    // SAFETY: the status is alive while the call writes in it.
    let known = unsafe { GetSystemPowerStatus(&mut status) } != 0;
    known && status.ACLineStatus == 0
}

#[cfg(windows)]
pub fn is_used() -> bool {
    use windows_sys::Win32::System::SystemInformation::GetTickCount;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
    const QUIET_MS: u32 = 5 * 60 * 1000;
    let mut last = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    // SAFETY: the structure is alive while the call writes in it, and says its size.
    let (known, now) = unsafe { (GetLastInputInfo(&mut last) != 0, GetTickCount()) };
    known && now.wrapping_sub(last.dwTime) < QUIET_MS
}

#[cfg(not(any(windows, target_os = "linux")))]
fn is_on_battery() -> bool {
    false
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn is_used() -> bool {
    false
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::fs;

    use super::*;
    use crate::identity::tests::Folder;

    #[test]
    fn tells_the_battery_of_a_laptop_from_the_one_of_a_mouse() {
        let folder = Folder::new();
        let supply = |name: &str, files: &[(&str, &str)]| {
            fs::create_dir_all(folder.0.join(name)).unwrap();
            for (file, text) in files {
                fs::write(folder.0.join(name).join(file), format!("{text}\n")).unwrap();
            }
        };
        assert!(!is_on_battery_in(&folder.0));
        supply("mouse", &[("type", "Battery"), ("scope", "Device"), ("status", "Discharging")]);
        assert!(!is_on_battery_in(&folder.0));
        supply("BAT0", &[("type", "Battery"), ("status", "Discharging")]);
        supply("AC", &[("type", "Mains"), ("online", "0")]);
        assert!(is_on_battery_in(&folder.0));
        // A weak charger: plugged in, and the battery still goes down.
        supply("AC", &[("type", "Mains"), ("online", "1")]);
        assert!(!is_on_battery_in(&folder.0));
    }
}
