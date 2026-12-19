/* src/network/network_wrapper.rs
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
use crate::hw_db::device_name;
use crate::network::network_manager::NetworkManagerProxy;
use crate::network::{ip, stats, temperature, util, wireless, TransferStats};
use crate::sync;
use magpie_platform::network::{Connection, ConnectionKind, ConnectionState};
use std::collections::HashMap;
use tokio::runtime::Handle;
use zbus::Proxy;

pub struct NetworkWrapper {
    pub connection: Connection,
    pub if_index: u32,

    pub device_proxy: Option<Proxy<'static>>,
}

fn sysfs_hw_address(iface: &str) -> String {
    let path = format!("/sys/class/net/{iface}/address");
    std::fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn sysfs_device_syspath(iface: &str) -> Option<String> {
    let path = format!("/sys/class/net/{iface}/device");
    std::fs::canonicalize(path)
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
}

fn sysfs_connection_state(iface: &str) -> ConnectionState {
    let operstate = std::fs::read_to_string(format!("/sys/class/net/{iface}/operstate"))
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    match operstate.as_str() {
        "up" => ConnectionState::Connected,
        "down" | "notpresent" => ConnectionState::Disconnected,
        "lowerlayerdown" => ConnectionState::Unavailable,
        "dormant" => ConnectionState::Connecting,
        "unknown" => {
            // Virtual/TUN interfaces often report operstate "unknown" even when carrier=1
            let carrier = std::fs::read_to_string(format!("/sys/class/net/{iface}/carrier"))
                .ok()
                .and_then(|s| s.trim().parse::<u8>().ok());
            if carrier == Some(1) {
                ConnectionState::Connected
            } else {
                ConnectionState::Unknown
            }
        }
        _ => ConnectionState::Unknown,
    }
}

impl NetworkWrapper {
    pub fn new(
        rt: &Handle,
        proxy: Option<&NetworkManagerProxy>,
        bus: Option<&zbus::Connection>,
        if_index: u32,
        iface: &str,
    ) -> Option<Self> {
        let mut conn = Connection::default();

        let device_proxy = match (proxy, bus) {
            (Some(proxy), Some(bus)) => match sync!(rt, proxy.get_device_by_ip_iface(iface)) {
                Ok(device_path) => match sync!(
                    rt,
                    zbus::Proxy::new(
                        bus,
                        "org.freedesktop.NetworkManager",
                        device_path,
                        "org.freedesktop.NetworkManager.Device"
                    )
                ) {
                    Ok(p) => Some(p),
                    Err(e) => {
                        log::debug!("Failed to get NM device proxy for {iface}, using sysfs: {e}");
                        None
                    }
                },
                Err(e) => {
                    log::debug!("NM has no device for {iface}, using sysfs fallback: {e}");
                    None
                }
            },
            _ => None,
        };

        let syspath = device_proxy
            .as_ref()
            .and_then(|dp| sync!(rt, dp.get_property::<String>("Udi")).ok())
            .or_else(|| sysfs_device_syspath(iface));

        conn.hw_address = device_proxy
            .as_ref()
            .and_then(|dp| sync!(rt, dp.get_property::<String>("HwAddress")).ok())
            .unwrap_or_else(|| sysfs_hw_address(iface));

        let device_type = device_proxy
            .as_ref()
            .and_then(|dp| sync!(rt, dp.get_property::<u32>("DeviceType")).ok());
        conn.kind = util::connection_kind(device_type, iface) as i32;

        conn.id = iface.to_owned();
        conn.device_name = syspath.as_deref().and_then(device_name);

        Some(Self {
            connection: conn,
            if_index,

            device_proxy,
        })
    }

    // TODO: are all fields from constructor (type, hw_addr) actually static or should they be refreshed here
    pub fn refresh(
        &mut self,
        rt: &Handle,
        stats_cache: &mut HashMap<String, TransferStats>,
        bus: Option<&zbus::Connection>,
    ) {
        self.connection.wireless_connection = match &self.device_proxy {
            Some(dp) if self.connection.kind == ConnectionKind::Wireless as i32 => {
                wireless::wireless_connection(&self.connection.id, rt, dp)
            }
            _ => None,
        };

        self.connection.state = match &self.device_proxy {
            Some(dp) => match sync!(rt, dp.get_property::<u32>("State")) {
                Ok(p) => match p {
                    0 => ConnectionState::Unknown,
                    10 => ConnectionState::Unknown,
                    20 => ConnectionState::Unavailable,
                    30 => ConnectionState::Disconnected,
                    40 => ConnectionState::Connecting,
                    50 => ConnectionState::Connecting,
                    60 => ConnectionState::NeedsAuth,
                    70 => ConnectionState::ConfiguringIp,
                    80 => ConnectionState::ConfiguringIp,
                    90 => ConnectionState::Connecting,
                    100 => ConnectionState::Connected,
                    110 => ConnectionState::Disconnecting,
                    120 => ConnectionState::Failed,
                    _ => ConnectionState::Unknown,
                },
                Err(e) => {
                    log::debug!(
                        "Failed to get NM state for {}, falling back to sysfs: {e}",
                        self.connection.id
                    );
                    sysfs_connection_state(&self.connection.id)
                }
            },
            None => sysfs_connection_state(&self.connection.id),
        } as i32;

        let (tx_bytes, rx_bytes) = stats::bytes_transfered(&self.connection.id);
        (
            self.connection.tx_total_bytes,
            self.connection.rx_total_bytes,
        ) = (tx_bytes.unwrap_or(0), rx_bytes.unwrap_or(0));

        (
            self.connection.tx_rate_bytes_ps,
            self.connection.rx_rate_bytes_ps,
        ) = stats::transfer_rates(
            &self.connection.id,
            stats_cache,
            self.connection.tx_total_bytes,
            self.connection.rx_total_bytes,
        );

        self.connection.max_speed_bytes_ps = stats::max_speed(&self.connection.id);

        self.connection.temperature_milli_k = temperature::temperature_milli_k(&self.connection.id);

        match (bus, &self.device_proxy) {
            (Some(bus), Some(dp)) => {
                self.connection.ipv4_address = ip::ipv4_address(&self.connection.id, rt, bus, dp);
                self.connection.ipv6_address = ip::ipv6_address(&self.connection.id, rt, bus, dp);
            }
            _ => {
                self.connection.ipv4_address = None;
                self.connection.ipv6_address = None;
            }
        }
    }
}
