/* src/hw_db.rs
 *
 * Copyright 2026 Mission Center Developers
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU General Public License as published by
 * the Free Software Foundation, either version 3 of the License, or
 * (at your option) any later version.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY; without even the implied warranty of
 * MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 * GNU General Public License for more details.
 *
 * You should have received a copy of the GNU General Public License
 * along with this program.  If not, see <http://www.gnu.org/licenses/>.
 *
 * SPDX-License-Identifier: GPL-3.0-or-later
 */

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use rusqlite::{OpenFlags, OptionalExtension};

fn hardware_db() -> &'static Path {
    static MC_MAGPIE_HW_DB: OnceLock<PathBuf> = OnceLock::new();

    MC_MAGPIE_HW_DB
        .get_or_init(|| {
            if let Ok(path) = std::env::var("MC_MAGPIE_HW_DB") {
                PathBuf::from(path).canonicalize().unwrap_or_else(|e| {
                    log::error!(
                        "Failed to canonicalize hardware database location: {e}. \
                         Using default location"
                    );
                    PathBuf::from("/usr/share/coruja-task-monitor/hw.db")
                })
            } else {
                log::debug!("MC_MAGPIE_HW_DB not set, using default hardware database location");
                PathBuf::from("/usr/share/coruja-task-monitor/hw.db")
            }
        })
        .as_path()
}

pub fn device_name(udi: &str) -> Option<String> {
    resolve_device_name(open_hardware_db().as_ref(), udi)
}

fn open_hardware_db() -> Option<rusqlite::Connection> {
    match rusqlite::Connection::open_with_flags(
        hardware_db(),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) {
        Ok(conn) => Some(conn),
        Err(e) => {
            log::warn!("Failed to open hardware database: {e}");
            None
        }
    }
}

fn resolve_device_name(conn: Option<&rusqlite::Connection>, udi: &str) -> Option<String> {
    conn.and_then(|conn| device_model_name(conn, modaliases(udi)))
        .or_else(|| usb_product_name(udi))
}

fn device_ancestors(udi: &str) -> impl Iterator<Item = &Path> {
    Path::new(udi).ancestors().take(4)
}

fn modaliases(udi: &str) -> impl Iterator<Item = String> + '_ {
    device_ancestors(udi).filter_map(|path| std::fs::read_to_string(path.join("modalias")).ok())
}

fn usb_product_name(udi: &str) -> Option<String> {
    // Only USB device nodes have idVendor.
    let usb_device = device_ancestors(udi).find(|path| path.join("idVendor").is_file())?;
    let product = std::fs::read_to_string(usb_device.join("product")).ok()?;
    let product = product
        .split(|c: char| c.is_control() || c.is_whitespace())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    (!product.is_empty()).then_some(product)
}

fn device_model_name(
    conn: &rusqlite::Connection,
    modaliases: impl IntoIterator<Item = String>,
) -> Option<String> {
    for modalias in modaliases {
        let modalias = modalias.trim();
        let model_name = model_name(conn, modalias);
        if model_name.is_some() || modalias.starts_with("pci:") || modalias.starts_with("usb:") {
            return model_name;
        }
    }

    None
}

fn model_name(conn: &rusqlite::Connection, modalias: &str) -> Option<String> {
    let mut stmt = match conn.prepare("SELECT value FROM models WHERE key = ?1") {
        Ok(s) => s,
        Err(e) => {
            log::warn!("Failed to find model: Prepare query failed: {e}");
            return None;
        }
    };

    for len in (1..=modalias.len()).rev() {
        let Some(key) = modalias.get(..len) else {
            continue;
        };

        match stmt
            .query_row([key], |row| row.get::<usize, String>(0))
            .optional()
        {
            Ok(Some(model_name)) => return Some(model_name),
            Ok(None) => {}
            Err(e) => {
                log::warn!("Failed to find model: Query failed: {e}");
                return None;
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    struct Fixture(PathBuf);

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn sysfs_fixture(name: &str) -> Fixture {
        static SEQ: AtomicUsize = AtomicUsize::new(0);

        let unique = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "magpie-device-name-test-{name}-{}-{unique}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        Fixture(root)
    }

    const PIXEL_NCM_MODALIAS: &str = "usb:v18D1p4EEBd0510dc00dsc00dp00ic02isc0Dip00in00\n";
    const RTL_MODALIAS: &str = "usb:v0BDApB812d0210dc00dsc00dp00icFFiscFFipFFin00\n";

    fn usb_net_device(fixture: &Fixture, modalias: &str, product: &str) -> String {
        let usb_device = fixture
            .0
            .join("sys/devices/pci0000:00/0000:00:14.0/usb1/1-2");
        let interface = usb_device.join("1-2:1.0");
        let net_device = interface.join("net/usb0");

        std::fs::create_dir_all(&net_device).unwrap();
        std::fs::write(usb_device.join("idVendor"), modalias[5..9].to_lowercase()).unwrap();
        std::fs::write(usb_device.join("product"), product).unwrap();
        std::fs::write(interface.join("modalias"), modalias).unwrap();

        net_device.to_str().unwrap().to_owned()
    }

    #[test]
    fn ignores_usb_product_string_of_parent_hub() {
        let fixture = sysfs_fixture("usb-parent-hub");
        let root_hub = fixture.0.join("sys/devices/pci0000:00/0000:00:14.0/usb1");
        let usb_device = root_hub.join("1-2");
        let net_device = usb_device.join("net/wlan0");
        std::fs::create_dir_all(&net_device).unwrap();
        std::fs::write(root_hub.join("idVendor"), "1d6b\n").unwrap();
        std::fs::write(root_hub.join("product"), "xHCI Host Controller\n").unwrap();
        std::fs::write(usb_device.join("idVendor"), "0bda\n").unwrap();

        assert_eq!(usb_product_name(net_device.to_str().unwrap()), None);
    }

    #[test]
    fn prefers_database_name_over_usb_product_string() {
        let fixture = sysfs_fixture("resolve-known");
        let udi = usb_net_device(&fixture, RTL_MODALIAS, "USB 10/100/1000 LAN\n");

        assert_eq!(
            resolve_device_name(Some(&test_db()), &udi).as_deref(),
            Some("rtl")
        );
    }

    #[test]
    fn falls_back_to_usb_product_string_for_unknown_device() {
        let fixture = sysfs_fixture("resolve-unknown");
        let udi = usb_net_device(&fixture, PIXEL_NCM_MODALIAS, "Pixel 6\n");

        assert_eq!(
            resolve_device_name(Some(&test_db()), &udi).as_deref(),
            Some("Pixel 6")
        );
    }

    fn test_db() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE models (key TEXT PRIMARY KEY, value TEXT);
             INSERT INTO models VALUES
                 ('pci:v00008086d000002F0', 'device'),
                 ('pci:v00008086d000002F0sv00008086sd00000034', 'sub34'),
                 ('pci:v00008086d000002F0sv00008086sd00000070', 'sub70'),
                 ('pci:v00008086d000002F0sv00008086sd00000074', 'sub74'),
                 ('pci:v00008086d0000F1A8', 'ssd'),
                 ('pci:v00008086d00007A38', 'root port'),
                 ('pci:v00001AF4d00001000', 'virtio-net'),
                 ('usb:v0BDApB812', 'rtl');",
        )
        .unwrap();
        conn
    }

    fn lookup(modalias: &str) -> Option<String> {
        model_name(&test_db(), modalias)
    }

    fn lookup_device(modaliases: &[&str]) -> Option<String> {
        device_model_name(&test_db(), modaliases.iter().map(|m| m.to_string()))
    }

    #[test]
    fn matches_exact_subsystem() {
        assert_eq!(
            lookup("pci:v00008086d000002F0sv00008086sd00000074bc02sc80i00").as_deref(),
            Some("sub74")
        );
    }

    #[test]
    fn matches_key_of_full_length() {
        assert_eq!(
            lookup("pci:v00008086d000002F0sv00008086sd00000074").as_deref(),
            Some("sub74")
        );
    }

    #[test]
    fn falls_back_to_device_for_unknown_subsystem() {
        assert_eq!(
            lookup("pci:v00008086d000002F0sv00001234sd00005678bc02sc80i00").as_deref(),
            Some("device")
        );
    }

    #[test]
    fn rejects_unknown_device() {
        assert_eq!(
            lookup("pci:v00008086d0000FFFEsv00008086sd00000000bc02sc80i00"),
            None
        );
    }

    #[test]
    fn matches_usb_device() {
        assert_eq!(
            lookup("usb:v0BDApB812d0210dc00dsc00dp00icFFiscFFipFFin00").as_deref(),
            Some("rtl")
        );
    }

    #[test]
    fn rejects_unrelated_bus() {
        assert_eq!(lookup("virtio:d00000001v00001AF4"), None);
    }

    #[test]
    fn ignores_non_bus_devices() {
        assert_eq!(
            lookup_device(&[
                "virtio:d00000001v00001AF4\n",
                "pci:v00001AF4d00001000sv00001AF4sd00000001bc02sc00i00\n",
            ])
            .as_deref(),
            Some("virtio-net")
        );
    }

    #[test]
    fn stops_at_unknown_bus_device() {
        assert_eq!(
            lookup_device(&[
                "pci:v00008086d0000FFF0sv00008086sd00000000bc02sc80i00",
                "pci:v00008086d00007A38sv00000000sd00000000bc06sc04i00",
            ]),
            None
        );
    }
}
