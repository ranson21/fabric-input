//! A pad's light bar: the colour a DualShock 4 or DualSense shows.
//!
//! The Linux drivers (`hid-sony`, `hid-playstation`) expose the bar as LED
//! class devices under the pad's HID device in sysfs, not under the evdev
//! node. Two shapes exist:
//!
//! - **Three LEDs**, `<name>:red`, `<name>:green`, `<name>:blue`
//!   (`hid-sony`), each with its own `brightness`.
//! - **One multicolour LED**, `<name>:rgb:indicator` (`hid-playstation`),
//!   with `multi_intensity` ("r g b") scaled by `brightness`.
//!
//! The LEDs are found through the evdev device's sysfs parent chain, the same
//! walk [`Identity`](crate::Identity) uses, so two identical pads never
//! cross: the LEDs written are the ones in *that* pad's HID device.
//!
//! A pad with no such LEDs (most pads) is [`LightbarError::NoLightbar`]:
//! nothing is written and the caller can carry on.

use std::fs;
use std::path::{Path, PathBuf};

/// Why a light bar could not be set.
#[derive(Debug, thiserror::Error)]
pub enum LightbarError {
    /// The pad has no light bar the kernel exposes, or this backend cannot
    /// tell. Expected for most pads; not a fault.
    #[error("this pad has no light bar the kernel exposes")]
    NoLightbar,
    /// The LEDs exist but could not be written, usually permissions on
    /// `/sys/class/leds` (a udev rule grants it).
    #[error("could not write the light bar at {path}: {reason}")]
    Write { path: PathBuf, reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Leds {
    Separate {
        red: PathBuf,
        green: PathBuf,
        blue: PathBuf,
    },
    Multi(PathBuf),
}

/// Set the light bar of the pad behind the evdev node `devnode`
/// (`/dev/input/event23`) to `rgb`, using the live `/sys`.
pub fn set_lightbar(devnode: &Path, rgb: [u8; 3]) -> Result<(), LightbarError> {
    set_lightbar_in(Path::new("/sys"), devnode, rgb)
}

/// As [`set_lightbar`], with sysfs mounted at `sys`, so tests use a fake tree.
pub fn set_lightbar_in(sys: &Path, devnode: &Path, rgb: [u8; 3]) -> Result<(), LightbarError> {
    let leds = find(sys, devnode).ok_or(LightbarError::NoLightbar)?;
    write(&leds, rgb)
}

/// The light bar's current colour, so a caller can put it back later.
/// `None` for a pad with no light bar or an unreadable one.
pub fn lightbar(devnode: &Path) -> Option<[u8; 3]> {
    lightbar_in(Path::new("/sys"), devnode)
}

/// As [`lightbar`], with sysfs mounted at `sys`.
pub fn lightbar_in(sys: &Path, devnode: &Path) -> Option<[u8; 3]> {
    match find(sys, devnode)? {
        Leds::Separate { red, green, blue } => Some([level(&red)?, level(&green)?, level(&blue)?]),
        Leds::Multi(dir) => {
            let max = number(&dir.join("max_brightness"))?.max(1);
            let bright = number(&dir.join("brightness"))?;
            let intensity = fs::read_to_string(dir.join("multi_intensity")).ok()?;
            let mut parts = intensity.split_whitespace().map(|p| p.parse::<u32>().ok());
            let mut channel = || -> Option<u8> {
                let v = parts.next()??;
                Some((v * bright / max).min(255) as u8)
            };
            Some([channel()?, channel()?, channel()?])
        }
    }
}

fn find(sys: &Path, devnode: &Path) -> Option<Leds> {
    let node = devnode.file_name()?;
    let input = fs::canonicalize(sys.join("class/input").join(node).join("device")).ok()?;
    // The input directory, its `input` parent, then the HID device that owns
    // the LEDs. Stop there: higher up is the USB interface and the hubs.
    for dir in input.ancestors().take(3) {
        if let Some(leds) = leds_in(&dir.join("leds")) {
            return Some(leds);
        }
    }
    None
}

fn leds_in(dir: &Path) -> Option<Leds> {
    let mut names: Vec<(String, PathBuf)> = fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
        .collect();
    names.sort();
    let with = |suffix: &str| {
        names
            .iter()
            .find(|(n, _)| n.ends_with(suffix))
            .map(|(_, p)| p.clone())
    };
    if let (Some(red), Some(green), Some(blue)) = (with(":red"), with(":green"), with(":blue")) {
        return Some(Leds::Separate { red, green, blue });
    }
    names
        .iter()
        .find(|(n, p)| n.contains(":rgb") && p.join("multi_intensity").is_file())
        .map(|(_, p)| Leds::Multi(p.clone()))
}

fn number(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn level(dir: &Path) -> Option<u8> {
    let max = number(&dir.join("max_brightness"))?.max(1);
    Some((number(&dir.join("brightness"))? * 255 / max).min(255) as u8)
}

fn put(path: PathBuf, value: String) -> Result<(), LightbarError> {
    fs::write(&path, value).map_err(|e| LightbarError::Write {
        path,
        reason: e.to_string(),
    })
}

fn write(leds: &Leds, rgb: [u8; 3]) -> Result<(), LightbarError> {
    match leds {
        Leds::Separate { red, green, blue } => {
            for (dir, v) in [(red, rgb[0]), (green, rgb[1]), (blue, rgb[2])] {
                let max = number(&dir.join("max_brightness")).unwrap_or(255).max(1);
                put(
                    dir.join("brightness"),
                    (u32::from(v) * max / 255).to_string(),
                )?;
            }
        }
        Leds::Multi(dir) => {
            let max = number(&dir.join("max_brightness")).unwrap_or(255).max(1);
            put(dir.join("brightness"), max.to_string())?;
            put(
                dir.join("multi_intensity"),
                format!("{} {} {}", rgb[0], rgb[1], rgb[2]),
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A fake sysfs tree, removed when dropped. Test double only: nothing
    /// here touches `/sys` or a real LED.
    struct Sys(PathBuf);

    impl Sys {
        fn new() -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "fabric-input-lightbar-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Sys(dir)
        }

        fn file(&self, rel: &str, contents: &str) {
            let path = self.0.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }

        fn read(&self, rel: &str) -> String {
            fs::read_to_string(self.0.join(rel))
                .unwrap()
                .trim()
                .to_string()
        }

        /// A HID device `hid` holding an input `inputN`, linked from
        /// `class/input/<node>/device` as the kernel does.
        fn pad(&self, hid: &str, input: &str, node: &str) {
            let dir = format!("devices/usb1/{hid}/input/{input}");
            fs::create_dir_all(self.0.join(&dir)).unwrap();
            let class = self.0.join("class/input").join(node);
            fs::create_dir_all(&class).unwrap();
            std::os::unix::fs::symlink(self.0.join(dir), class.join("device")).unwrap();
        }

        fn separate(&self, hid: &str, max: u32) {
            for c in ["red", "green", "blue"] {
                let led = format!("devices/usb1/{hid}/leds/{hid}:{c}");
                self.file(&format!("{led}/brightness"), "0\n");
                self.file(&format!("{led}/max_brightness"), &format!("{max}\n"));
            }
        }

        fn multi(&self, hid: &str) {
            let led = format!("devices/usb1/{hid}/leds/input9:rgb:indicator");
            self.file(&format!("{led}/brightness"), "0\n");
            self.file(&format!("{led}/max_brightness"), "255\n");
            self.file(&format!("{led}/multi_intensity"), "0 0 0\n");
        }

        fn set(&self, node: &str, rgb: [u8; 3]) -> Result<(), LightbarError> {
            set_lightbar_in(&self.0, &Path::new("/dev/input").join(node), rgb)
        }
    }

    impl Drop for Sys {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn three_leds_take_one_channel_each() {
        let sys = Sys::new();
        sys.pad("0003:054C:09CC.0001", "input9", "event9");
        sys.separate("0003:054C:09CC.0001", 255);
        sys.set("event9", [10, 20, 30]).unwrap();
        let led = "devices/usb1/0003:054C:09CC.0001/leds/0003:054C:09CC.0001";
        assert_eq!(sys.read(&format!("{led}:red/brightness")), "10");
        assert_eq!(sys.read(&format!("{led}:green/brightness")), "20");
        assert_eq!(sys.read(&format!("{led}:blue/brightness")), "30");
        assert_eq!(
            lightbar_in(&sys.0, Path::new("/dev/input/event9")),
            Some([10, 20, 30])
        );
    }

    #[test]
    fn a_led_with_a_smaller_range_is_scaled() {
        let sys = Sys::new();
        sys.pad("hid1", "input9", "event9");
        sys.separate("hid1", 1);
        sys.set("event9", [255, 0, 255]).unwrap();
        assert_eq!(sys.read("devices/usb1/hid1/leds/hid1:red/brightness"), "1");
        assert_eq!(
            sys.read("devices/usb1/hid1/leds/hid1:green/brightness"),
            "0"
        );
    }

    #[test]
    fn a_multicolour_led_is_lit_at_full_and_given_the_intensity() {
        let sys = Sys::new();
        sys.pad("hid1", "input9", "event9");
        sys.multi("hid1");
        sys.set("event9", [200, 0, 100]).unwrap();
        let led = "devices/usb1/hid1/leds/input9:rgb:indicator";
        assert_eq!(sys.read(&format!("{led}/multi_intensity")), "200 0 100");
        assert_eq!(sys.read(&format!("{led}/brightness")), "255");
        assert_eq!(
            lightbar_in(&sys.0, Path::new("/dev/input/event9")),
            Some([200, 0, 100])
        );
    }

    #[test]
    fn two_pads_do_not_cross() {
        let sys = Sys::new();
        sys.pad("hidA", "input9", "event9");
        sys.pad("hidB", "input10", "event10");
        sys.separate("hidA", 255);
        sys.separate("hidB", 255);
        sys.set("event10", [1, 2, 3]).unwrap();
        assert_eq!(sys.read("devices/usb1/hidA/leds/hidA:red/brightness"), "0");
        assert_eq!(sys.read("devices/usb1/hidB/leds/hidB:red/brightness"), "1");
    }

    #[test]
    fn a_pad_without_leds_is_no_lightbar_and_nothing_is_written() {
        let sys = Sys::new();
        sys.pad("hid1", "input9", "event9");
        assert!(matches!(
            sys.set("event9", [1, 2, 3]),
            Err(LightbarError::NoLightbar)
        ));
        assert_eq!(lightbar_in(&sys.0, Path::new("/dev/input/event9")), None);
    }

    #[test]
    fn a_player_indicator_led_is_not_a_light_bar() {
        let sys = Sys::new();
        sys.pad("hid1", "input9", "event9");
        sys.file(
            "devices/usb1/hid1/leds/input9:white:player-1/brightness",
            "0",
        );
        assert!(matches!(
            sys.set("event9", [1, 2, 3]),
            Err(LightbarError::NoLightbar)
        ));
    }

    #[test]
    fn a_missing_node_is_no_lightbar() {
        let sys = Sys::new();
        assert!(matches!(
            sys.set("event77", [1, 2, 3]),
            Err(LightbarError::NoLightbar)
        ));
    }

    #[test]
    fn an_unwritable_led_is_a_write_error_not_no_lightbar() {
        let sys = Sys::new();
        sys.pad("hid1", "input9", "event9");
        sys.separate("hid1", 255);
        // A directory where the brightness file should be cannot be written.
        let b = sys.0.join("devices/usb1/hid1/leds/hid1:red/brightness");
        fs::remove_file(&b).unwrap();
        fs::create_dir(&b).unwrap();
        assert!(matches!(
            sys.set("event9", [1, 2, 3]),
            Err(LightbarError::Write { .. })
        ));
    }
}
