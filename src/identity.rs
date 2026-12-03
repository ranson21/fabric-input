//! Which physical pad a device is, across reconnects and restarts.
//!
//! [`ModelId`](crate::ModelId) says what *kind* of pad is connected and
//! [`DeviceId`](crate::DeviceId) tells two connected pads apart only while
//! they stay connected. Neither survives the question a household asks:
//! "is this Max's pad or Reed's?" — two identical pads share a model, and a
//! runtime id is gone with the next restart. An [`Identity`] is the third
//! key, read once at connect from what the kernel already knows about the
//! device:
//!
//! 1. **The pad's own Bluetooth address**, from the evdev `uniq`. Bluetooth
//!    pads always carry it, and `hid-playstation` and `hid-nintendo` fill it
//!    with the same address over a cable, so a DualSense is one identity on
//!    USB and over the air.
//! 2. **The USB serial** (`iSerial`), where a wired pad has a real one.
//! 3. **The USB socket** it is plugged into, otherwise. This is
//!    [weak](Identity::is_weak): two identical serial-less pads swap
//!    identities when they swap sockets, and nothing can see that.
//!
//! The reading is a pure function over a sysfs tree, so it is tested here
//! against fixture trees rather than hardware.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

/// A stable identity for one physical pad.
///
/// What it identifies is the thing the kernel can see. A wireless receiver
/// (an Xbox adapter, a 2.4 GHz dongle) is identified as the receiver, not as
/// whichever pad is talking to it; this crate cannot tell those apart.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Identity {
    /// The pad's Bluetooth address, upper case and colon separated.
    Bluetooth { address: String },
    /// A wired pad's USB serial number, with its vendor and product so two
    /// makers' serials cannot collide.
    UsbSerial {
        vendor: u16,
        product: u16,
        serial: String,
    },
    /// The USB socket a serial-less pad is plugged into, as the kernel's
    /// port path (`1-3.2`: bus 1, port 3, then port 2 of the hub there).
    /// Weak: see [`Identity::is_weak`].
    UsbPort {
        vendor: u16,
        product: u16,
        port: String,
    },
    /// Nothing stable could be read: a backend with no sysfs, a device that
    /// is neither Bluetooth nor USB, or one whose files could not be read.
    Unknown,
}

impl Identity {
    /// The identity as one string, fit to store and compare, or `None` for
    /// [`Identity::Unknown`]. The forms are:
    ///
    /// - `bt:A4:53:85:0F:2A:4F`
    /// - `usb:045e:0b12:3039363431313730`
    /// - `port:0079:0126@1-3.2`
    ///
    /// These strings are persisted by consumers, so they must not change.
    pub fn key(&self) -> Option<String> {
        match self {
            Identity::Bluetooth { address } => Some(format!("bt:{address}")),
            Identity::UsbSerial {
                vendor,
                product,
                serial,
            } => Some(format!("usb:{vendor:04x}:{product:04x}:{serial}")),
            Identity::UsbPort {
                vendor,
                product,
                port,
            } => Some(format!("port:{vendor:04x}:{product:04x}@{port}")),
            Identity::Unknown => None,
        }
    }

    /// Whether this names the pad itself (`true`) rather than only where it
    /// is plugged in. A weak identity must never be trusted to say *whose*
    /// pad it is on its own: swapping two identical pads between sockets
    /// swaps their identities.
    pub fn is_weak(&self) -> bool {
        matches!(self, Identity::UsbPort { .. })
    }

    /// Whether there is an identity at all.
    pub fn is_known(&self) -> bool {
        !matches!(self, Identity::Unknown)
    }

    /// Read the identity of the input device behind an evdev node such as
    /// `/dev/input/event23`, from the live `/sys`.
    pub fn of_devnode(devnode: &Path) -> Identity {
        Self::of_devnode_in(Path::new("/sys"), devnode)
    }

    /// As [`Identity::of_devnode`], with sysfs mounted at `sys`, so tests can
    /// supply a fixture tree.
    pub fn of_devnode_in(sys: &Path, devnode: &Path) -> Identity {
        let Some(node) = devnode.file_name() else {
            return Identity::Unknown;
        };
        let device = sys.join("class/input").join(node).join("device");
        match fs::canonicalize(&device) {
            Ok(input) => Self::of_input_dir(&input),
            Err(_) => Identity::Unknown,
        }
    }

    /// Read the identity from an input device's sysfs directory (the
    /// `inputN` directory, holding `uniq`, `phys` and `id/`).
    pub fn of_input_dir(input: &Path) -> Identity {
        if let Some(address) = read(input, "uniq").as_deref().and_then(address) {
            return Identity::Bluetooth { address };
        }
        // Only a USB device may take a USB ancestor's facts. A Bluetooth pad
        // with no address sits below the Bluetooth dongle, which is itself a
        // USB device, and must not be mistaken for it.
        if read_hex(input, "id/bustype") != Some(BUS_USB) {
            return Identity::Unknown;
        }
        let (Some(vendor), Some(product)) =
            (read_hex(input, "id/vendor"), read_hex(input, "id/product"))
        else {
            return Identity::Unknown;
        };
        let Some(usb) = usb_device(input) else {
            return Identity::Unknown;
        };
        if let Some(serial) = read(&usb, "serial").as_deref().and_then(serial) {
            return Identity::UsbSerial {
                vendor,
                product,
                serial,
            };
        }
        match usb.file_name().and_then(|n| n.to_str()) {
            Some(port) if is_port_path(port) => Identity::UsbPort {
                vendor,
                product,
                port: port.to_string(),
            },
            _ => Identity::Unknown,
        }
    }
}

impl fmt::Display for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.key() {
            Some(key) => f.write_str(&key),
            None => f.write_str("unknown"),
        }
    }
}

/// `BUS_USB` from `linux/input.h`.
const BUS_USB: u16 = 0x0003;

fn read(dir: &Path, file: &str) -> Option<String> {
    fs::read_to_string(dir.join(file))
        .ok()
        .map(|s| s.trim().to_string())
}

fn read_hex(dir: &Path, file: &str) -> Option<u16> {
    u16::from_str_radix(&read(dir, file)?, 16).ok()
}

/// The nearest ancestor that is a USB *device* (it has `idVendor`), not an
/// interface. The nearest, because the hubs above it are USB devices too.
fn usb_device(input: &Path) -> Option<PathBuf> {
    input
        .ancestors()
        .skip(1)
        .find(|dir| dir.join("idVendor").is_file())
        .map(Path::to_path_buf)
}

/// A `uniq` that is a usable Bluetooth address, normalised to upper case.
///
/// Six colon-separated hex octets. All zeros and all ones are what some
/// clones put there instead of nothing, and would make every such pad the
/// same pad.
pub(crate) fn address(uniq: &str) -> Option<String> {
    let octets: Vec<&str> = uniq.trim().split(':').collect();
    let well_formed = octets.len() == 6
        && octets
            .iter()
            .all(|o| o.len() == 2 && o.chars().all(|c| c.is_ascii_hexdigit()));
    if !well_formed {
        return None;
    }
    let address = uniq.trim().to_ascii_uppercase();
    if address == "00:00:00:00:00:00" || address == "FF:FF:FF:FF:FF:FF" {
        return None;
    }
    Some(address)
}

/// A USB serial worth keying on: not blank, not all zeros, and printable.
pub(crate) fn serial(raw: &str) -> Option<String> {
    let s = raw.trim();
    let placeholder = s.chars().all(|c| c == '0' || c == ' ');
    if s.is_empty() || placeholder || s.chars().any(|c| c.is_control()) {
        return None;
    }
    Some(s.to_string())
}

/// A kernel USB port path: `<bus>-<port>[.<port>…]`, digits only. The root
/// hub (`usb1`) and an interface (`1-3:1.0`) are not one.
pub(crate) fn is_port_path(name: &str) -> bool {
    let Some((bus, ports)) = name.split_once('-') else {
        return false;
    };
    let digits = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit());
    digits(bus) && ports.split('.').all(digits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A throwaway sysfs tree, removed when dropped.
    struct Sys(PathBuf);

    impl Sys {
        fn new() -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "fabric-input-identity-{}-{}",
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
            fs::write(path, format!("{contents}\n")).unwrap();
        }

        /// `class/input/<node>/device` pointing at `input`, as the kernel lays it out.
        fn node(&self, node: &str, input: &str) {
            let class = self.0.join("class/input").join(node);
            fs::create_dir_all(&class).unwrap();
            std::os::unix::fs::symlink(self.0.join(input), class.join("device")).unwrap();
        }

        fn identity(&self, node: &str) -> Identity {
            Identity::of_devnode_in(&self.0, &Path::new("/dev/input").join(node))
        }
    }

    impl Drop for Sys {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const USB_HUB: &str = "devices/pci0000:00/0000:00:14.0/usb1";

    /// A wired pad at `port` below the root hub, with an optional serial and
    /// `uniq`, laid out as the kernel does: device, interface, HID, input.
    fn wired(sys: &Sys, port: &str, ids: (&str, &str), serial: Option<&str>, uniq: &str) -> String {
        sys.file(&format!("{USB_HUB}/idVendor"), "1d6b");
        sys.file(&format!("{USB_HUB}/serial"), "0000:00:14.0");
        let dev = format!("{USB_HUB}/{port}");
        sys.file(&format!("{dev}/idVendor"), ids.0);
        if let Some(serial) = serial {
            sys.file(&format!("{dev}/serial"), serial);
        }
        let input = format!(
            "{dev}/{port}:1.0/0003:{}:{}.0001/input/input23",
            ids.0.to_uppercase(),
            ids.1.to_uppercase()
        );
        sys.file(&format!("{input}/id/bustype"), "0003");
        sys.file(&format!("{input}/id/vendor"), ids.0);
        sys.file(&format!("{input}/id/product"), ids.1);
        sys.file(&format!("{input}/uniq"), uniq);
        sys.file(
            &format!("{input}/phys"),
            &format!("usb-0000:00:14.0-{port}/input0"),
        );
        input
    }

    #[test]
    fn a_bluetooth_pad_is_its_address_not_the_dongle_it_talks_through() {
        let sys = Sys::new();
        // The Bluetooth dongle is a USB device with a serial of its own.
        let dongle = format!("{USB_HUB}/1-9");
        sys.file(&format!("{dongle}/idVendor"), "8087");
        sys.file(&format!("{dongle}/serial"), "DONGLESERIAL");
        let input =
            format!("{dongle}/1-9:1.0/bluetooth/hci0/hci0:256/0005:054C:09CC.0003/input/input30");
        sys.file(&format!("{input}/id/bustype"), "0005");
        sys.file(&format!("{input}/id/vendor"), "054c");
        sys.file(&format!("{input}/id/product"), "09cc");
        sys.file(&format!("{input}/uniq"), "a4:53:85:0f:2a:4f");
        sys.node("event30", &input);

        let id = sys.identity("event30");
        assert_eq!(id.key().as_deref(), Some("bt:A4:53:85:0F:2A:4F"));
        assert!(!id.is_weak());
    }

    #[test]
    fn a_bluetooth_pad_with_no_address_is_unknown_and_never_the_dongle() {
        let sys = Sys::new();
        let dongle = format!("{USB_HUB}/1-9");
        sys.file(&format!("{dongle}/idVendor"), "8087");
        sys.file(&format!("{dongle}/serial"), "DONGLESERIAL");
        let input =
            format!("{dongle}/1-9:1.0/bluetooth/hci0/hci0:256/0005:0000:0000.0004/input/input31");
        sys.file(&format!("{input}/id/bustype"), "0005");
        sys.file(&format!("{input}/id/vendor"), "0000");
        sys.file(&format!("{input}/id/product"), "0000");
        sys.file(&format!("{input}/uniq"), "");
        sys.node("event31", &input);

        assert_eq!(sys.identity("event31"), Identity::Unknown);
    }

    #[test]
    fn a_sony_pad_on_a_cable_is_the_same_pad_as_over_bluetooth() {
        // hid-playstation fills `uniq` with the pad's own address over USB.
        let sys = Sys::new();
        let input = wired(&sys, "1-3", ("054c", "0ce6"), None, "A4:53:85:0F:2A:4F");
        sys.node("event23", &input);

        assert_eq!(
            sys.identity("event23").key().as_deref(),
            Some("bt:A4:53:85:0F:2A:4F")
        );
    }

    #[test]
    fn a_wired_pad_with_a_serial_is_its_serial() {
        let sys = Sys::new();
        let input = wired(
            &sys,
            "1-3.2",
            ("045e", "0b12"),
            Some("3039363431313730"),
            "",
        );
        sys.node("event23", &input);

        let id = sys.identity("event23");
        assert_eq!(id.key().as_deref(), Some("usb:045e:0b12:3039363431313730"));
        assert!(!id.is_weak());
    }

    #[test]
    fn a_wired_pad_with_no_serial_is_its_socket_and_weak() {
        let sys = Sys::new();
        let input = wired(&sys, "1-3.2", ("0079", "0126"), None, "");
        sys.node("event23", &input);

        let id = sys.identity("event23");
        assert_eq!(id.key().as_deref(), Some("port:0079:0126@1-3.2"));
        assert!(id.is_weak());
    }

    #[test]
    fn a_placeholder_serial_falls_back_to_the_socket() {
        for placeholder in ["", "0000000000", "   "] {
            let sys = Sys::new();
            let input = wired(&sys, "2-1", ("0079", "0126"), Some(placeholder), "");
            sys.node("event5", &input);
            assert_eq!(
                sys.identity("event5").key().as_deref(),
                Some("port:0079:0126@2-1"),
                "serial {placeholder:?}"
            );
        }
    }

    #[test]
    fn the_root_hubs_serial_is_never_taken_for_the_pads() {
        // The pad's own device has no serial; the root hub above it does.
        // The nearest USB device is the pad, so the socket is used.
        let sys = Sys::new();
        let input = wired(&sys, "1-4", ("2dc8", "3106"), None, "");
        sys.node("event9", &input);
        assert_eq!(
            sys.identity("event9").key().as_deref(),
            Some("port:2dc8:3106@1-4")
        );
    }

    #[test]
    fn a_missing_node_or_a_non_usb_bus_is_unknown() {
        let sys = Sys::new();
        assert_eq!(sys.identity("event99"), Identity::Unknown);

        let input = "devices/platform/i8042/serio0/input/input3";
        sys.file(&format!("{input}/id/bustype"), "0011");
        sys.file(&format!("{input}/id/vendor"), "0001");
        sys.file(&format!("{input}/id/product"), "0001");
        sys.file(&format!("{input}/uniq"), "");
        sys.node("event3", input);
        assert_eq!(sys.identity("event3"), Identity::Unknown);
        assert_eq!(Identity::Unknown.key(), None);
        assert!(!Identity::Unknown.is_known());
    }

    #[test]
    fn addresses_are_normalised_and_placeholders_refused() {
        assert_eq!(
            address("a4:53:85:0f:2a:4f").as_deref(),
            Some("A4:53:85:0F:2A:4F")
        );
        assert_eq!(
            address(" A4:53:85:0F:2A:4F \n").as_deref(),
            Some("A4:53:85:0F:2A:4F")
        );
        assert_eq!(address("00:00:00:00:00:00"), None);
        assert_eq!(address("ff:ff:ff:ff:ff:ff"), None);
        assert_eq!(address(""), None);
        assert_eq!(address("A4:53:85:0F:2A"), None);
        assert_eq!(address("A4-53-85-0F-2A-4F"), None);
        assert_eq!(address("3039363431313730"), None);
    }

    #[test]
    fn port_paths_are_bus_dash_ports() {
        assert!(is_port_path("1-3"));
        assert!(is_port_path("1-3.2"));
        assert!(is_port_path("10-1.4.2"));
        assert!(!is_port_path("usb1"));
        assert!(!is_port_path("1-3:1.0"));
        assert!(!is_port_path("1-"));
        assert!(!is_port_path("1-3."));
    }

    #[test]
    fn keys_are_the_documented_forms() {
        let usb = Identity::UsbSerial {
            vendor: 0x45e,
            product: 0xb12,
            serial: "ABC".into(),
        };
        assert_eq!(usb.to_string(), "usb:045e:0b12:ABC");
        let port = Identity::UsbPort {
            vendor: 0x79,
            product: 0x126,
            port: "1-3.2".into(),
        };
        assert_eq!(port.to_string(), "port:0079:0126@1-3.2");
        assert_eq!(Identity::Unknown.to_string(), "unknown");
    }
}
