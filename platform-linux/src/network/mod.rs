/* src/network/mod.rs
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

use std::collections::HashMap;

use magpie_platform::network::Connection;

use crate::async_runtime;
use crate::network::network_wrapper::NetworkWrapper;
use crate::{sync, system_bus};

use interface_iter::InterfaceIter;
use network_manager::NetworkManagerProxy;

mod interface_iter;
mod ip;
mod network_manager;
mod network_wrapper;
mod stats;
mod temperature;
mod util;
mod wireless;

struct TransferStats {
    pub tx_bytes: u64,
    pub rx_bytes: u64,

    pub update_timestamp: std::time::Instant,
}

#[derive(Default)]
pub struct NetworkCache {
    proxy: Option<NetworkManagerProxy<'static>>,

    connection_wrappers: HashMap<String, NetworkWrapper>,
    connections: HashMap<String, Connection>,

    stats_cache: HashMap<String, TransferStats>,
}

impl magpie_platform::network::NetworkCache for NetworkCache {
    fn new() -> Self
    where
        Self: Sized,
    {
        let proxy = system_bus().and_then(|dbus_connection| {
            let rt = async_runtime();
            match sync!(rt, NetworkManagerProxy::new(dbus_connection)) {
                Ok(p) => Some(p),
                Err(e) => {
                    log::warn!("Failed to connect to NetworkManager, using sysfs fallback: {e}");
                    None
                }
            }
        });

        Self {
            proxy,

            connection_wrappers: Default::default(),
            connections: Default::default(),

            stats_cache: HashMap::new(),
        }
    }

    fn refresh(&mut self) {
        let proxy = self.proxy.as_ref();
        let system_bus = system_bus();

        self.connections.clear();
        let mut prev_nets = std::mem::take(&mut self.connection_wrappers);

        let rt = async_runtime();

        for interface in InterfaceIter::new() {
            let if_name = interface.name.as_ref();

            // TODO: skip based on type now that detection by name is (mostly) deprecated
            if if_name.starts_with("lo") {
                continue;
            }

            let mut network = match prev_nets.remove(if_name) {
                Some(n) if n.if_index == interface.index => n,
                _ => {
                    self.stats_cache.remove(if_name);

                    let Some(nw) =
                        NetworkWrapper::new(rt, proxy, system_bus, interface.index, if_name)
                    else {
                        continue;
                    };

                    nw
                }
            };

            network.refresh(rt, &mut self.stats_cache, system_bus);

            self.connections
                .insert(if_name.to_string(), network.connection.clone());
            self.connection_wrappers
                .insert(if_name.to_string(), network);
        }

        self.stats_cache
            .retain(|if_name, _| self.connections.contains_key(if_name));
    }

    fn cached_entries(&self) -> &HashMap<String, Connection> {
        &self.connections
    }
}
