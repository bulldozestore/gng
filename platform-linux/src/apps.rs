/* src/apps.rs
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

use std::collections::{HashMap, HashSet};
use std::num::NonZero;
use std::path::PathBuf;

use freedesktop_icons::{default_theme_gtk, lookup};
use zbus::names::OwnedUniqueName;
use zbus::proxy::PropertyStream;
use zbus::OwnedVariant;
use zbus::{Connection, Proxy};

use magpie_platform::apps::{App, Icon, IconKind};
use magpie_platform::processes::Process;
use magpie_platform::Mutex;

use crate::sync;
use crate::util::{async_runtime, stream_peeker, user_bus};

const APP_IGNORELIST: &[&str] = &[
    "guake-prefs",
    "org.codeberg.dnkl.foot-server",
    "org.codeberg.dnkl.footclient",
];

const BACKGROUND_MONITOR: &str = "org.freedesktop.background.Monitor";

type BackgroundAppList = Vec<HashMap<String, OwnedVariant>>;

async fn background_monitor_owner(bus: &Connection) -> Option<OwnedUniqueName> {
    let dbus = zbus::fdo::DBusProxy::new(bus).await.ok()?;
    dbus.get_name_owner(BACKGROUND_MONITOR.try_into().ok()?)
        .await
        .ok()
}

async fn receive_background_apps(
    bus: &Connection,
) -> Option<PropertyStream<'static, BackgroundAppList>> {
    let proxy = Proxy::new(
        bus,
        BACKGROUND_MONITOR,
        "/org/freedesktop/background/monitor",
        BACKGROUND_MONITOR,
    )
    .await
    .ok()?;
    Some(proxy.receive_property_changed("BackgroundApps").await)
}

struct ProcessNewType(Process);

impl app_rummage::Process for ProcessNewType {
    fn pid(&self) -> NonZero<u32> {
        NonZero::new(self.0.pid).expect("PID must never be zero")
    }

    fn executable_path(&self) -> Option<PathBuf> {
        if self.0.exe.is_empty() {
            None
        } else {
            Some(PathBuf::from(&self.0.exe))
        }
    }

    fn name(&self) -> &str {
        &self.0.name
    }

    fn cmdline(&self) -> &[String] {
        &self.0.cmd
    }
}

pub struct AppCache {
    apps: Vec<App>,
    background_apps: HashSet<String>,
    background_apps_owner: Option<OwnedUniqueName>,
    background_apps_receiver: Option<PropertyStream<'static, BackgroundAppList>>,
    cached_icons: HashMap<String, Icon>,
    unresolved_icons: HashMap<String, String>,
}

impl AppCache {
    fn refresh_background_apps(&mut self) {
        let Some(bus) = user_bus() else {
            return;
        };
        let rt = async_runtime();

        let owner = sync!(rt, background_monitor_owner(bus));
        if owner != self.background_apps_owner {
            match owner {
                Some(_) => log::info!("Background portal is running"),
                None => log::info!("Background portal stopped"),
            }
            self.background_apps.clear();
            self.background_apps_receiver = match owner {
                Some(_) => sync!(rt, receive_background_apps(bus)),
                None => None,
            };
            self.background_apps_owner = owner;
        }

        let Some(stream) = self.background_apps_receiver.as_mut() else {
            return;
        };
        if let Some(list) = sync!(rt, stream_peeker(stream)) {
            self.background_apps = list
                .iter()
                .filter_map(|app| app.get("app_id")?.downcast_ref::<&str>().ok())
                .map(str::to_owned)
                .collect();
        }
    }
}

impl magpie_platform::apps::AppCache for AppCache {
    fn new() -> Self
    where
        Self: Sized,
    {
        let mut cache = Self {
            apps: Vec::new(),
            background_apps: HashSet::new(),
            background_apps_owner: None,
            background_apps_receiver: None,
            cached_icons: HashMap::new(),
            unresolved_icons: HashMap::new(),
        };

        cache.refresh_background_apps();
        if cache.background_apps_owner.is_none() {
            log::info!("Background portal is not running");
        }

        cache
    }

    fn refresh(&mut self, processes: &Mutex<HashMap<u32, Process>>) {
        let start = std::time::Instant::now();

        let mut installed_apps = app_rummage::installed_apps();
        for app in APP_IGNORELIST {
            installed_apps.remove(*app);
        }

        let processes = processes
            .lock()
            .values()
            .map(|p| ProcessNewType(p.clone()))
            .collect::<Vec<_>>();

        let mut running_apps = app_rummage::running_apps(&installed_apps, &processes);

        for (running_app, _) in &running_apps {
            let Some(icon) = running_app.icon.as_ref() else {
                self.cached_icons
                    .insert(running_app.id.to_string(), Icon { icon: None });
                continue;
            };

            if !self.cached_icons.contains_key(running_app.id.as_ref())
                && !self.unresolved_icons.contains_key(running_app.id.as_ref())
            {
                self.unresolved_icons
                    .insert(running_app.id.to_string(), icon.to_string());
            }
        }

        self.refresh_background_apps();

        self.apps = running_apps
            .drain(..)
            .map(|(app, mut pids)| App {
                id: app.id.as_ref().to_string(),
                name: app.name.as_ref().to_string(),
                command: app
                    .exec
                    .as_ref()
                    .map(|exec| exec.as_ref().to_string())
                    .unwrap_or(String::new()),
                background: self.background_apps.contains(app.id.as_ref()),
                pids: pids.drain(..).map(NonZero::<u32>::get).collect(),
            })
            .collect();

        log::debug!(
            "PERF: Refreshed process information in {:?}",
            start.elapsed()
        );

        if !self.unresolved_icons.is_empty() {
            self.refresh_icons();
        }
    }

    fn refresh_icons(&mut self) {
        let start = std::time::Instant::now();

        for (appid, icon) in self.unresolved_icons.drain() {
            // We can't access `/snap` when packaged as a Snap, we can go through the hostfs though.
            // So update the icon path to reflect this change.
            let icon = if crate::is_snap() && icon.starts_with("/snap") {
                format!("{}{}", "/var/lib/snapd/hostfs", icon)
            } else {
                icon.to_string()
            };

            let resolved_icon = if std::fs::exists(&icon).unwrap_or(false) {
                match std::fs::read(&icon) {
                    Ok(bytes) => Icon {
                        icon: Some(IconKind::Data(bytes)),
                    },
                    Err(e) => {
                        log::warn!("Failed to read icon {icon} for {appid} ({e})");
                        Icon {
                            icon: Some(IconKind::Id(icon)),
                        }
                    }
                }
            } else {
                let active_theme = default_theme_gtk().unwrap_or_else(|| "hicolor".to_string());
                let icon_path = lookup(&icon)
                    .with_cache()
                    .with_size(64)
                    .with_theme(&active_theme)
                    .find()
                    .or_else(|| {
                        if active_theme != "hicolor" {
                            lookup(&icon)
                                .with_cache()
                                .with_size(64)
                                .with_theme("hicolor")
                                .find()
                        } else {
                            None
                        }
                    })
                    .or_else(|| {
                        ["/usr/share/pixmaps", "/run/host/share/pixmaps"]
                            .into_iter()
                            .flat_map(|dir| {
                                [
                                    format!("{dir}/{icon}"),
                                    format!("{dir}/{icon}.svg"),
                                    format!("{dir}/{icon}.png"),
                                    format!("{dir}/{icon}.xpm"),
                                ]
                            })
                            .map(PathBuf::from)
                            .find(|p| p.is_file())
                    });

                let icon_bytes = icon_path.as_ref().and_then(|path| std::fs::read(path).ok());
                if let Some(bytes) = icon_bytes {
                    log::debug!("Using {:?} for {} ", icon_path, appid);

                    Icon {
                        icon: Some(IconKind::Data(bytes)),
                    }
                } else {
                    Icon {
                        icon: Some(IconKind::Id(icon)),
                    }
                }
            };

            self.cached_icons.insert(appid.to_string(), resolved_icon);
        }

        log::debug!("App Icon cache refreshed in {:?}", start.elapsed());
    }

    fn cached_entries(&self) -> &[App] {
        &self.apps
    }

    fn cached_icons(&self) -> HashMap<String, Icon> {
        self.cached_icons.clone()
    }
}
