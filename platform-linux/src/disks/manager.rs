/* src/disks/manager.rs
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
use std::fmt::Write;
use std::path::Path;

use arrayvec::ArrayString;
use glob::glob;
use tokio::runtime::Handle;
use zbus::Variant;

use magpie_platform::disks::{
    DiskSmartData, DisksResponseErrorBlocker, DisksResponseErrorEjectFailed,
};
use magpie_platform::processes::Process;
use magpie_platform::Mutex;

use crate::disks::smart_data::smart_data;
use crate::disks::util;
use crate::sync;
use crate::util::{async_runtime, system_bus};

pub struct DisksManager {
    udisks2: Option<udisks2::Client>,
}

impl magpie_platform::disks::DisksManager for DisksManager {
    fn new() -> Self
    where
        Self: Sized,
    {
        let bus = match system_bus() {
            Some(bus) => bus.clone(),
            None => return Self { udisks2: None },
        };

        let rt = async_runtime();
        let udisks2 = match sync!(rt, udisks2::Client::new_for_connection(bus)) {
            Ok(udisks2) => Some(udisks2),
            Err(e) => {
                log::warn!("Failed to connect to udisks2: {}", e);
                None
            }
        };

        Self { udisks2 }
    }

    fn eject(
        &self,
        id: &str,
        processes: &Mutex<HashMap<u32, Process>>,
    ) -> Result<(), DisksResponseErrorEjectFailed> {
        let udisks2 = match &self.udisks2 {
            Some(udisks2) => udisks2,
            None => {
                log::error!("No udisks2 client available while trying to eject {id}");
                return Err(DisksResponseErrorEjectFailed {
                    blockers: Vec::new(),
                });
            }
        };

        let rt = async_runtime();

        let object = match udisks2.object(format!("/org/freedesktop/UDisks2/block_devices/{id}",)) {
            Ok(object) => object,
            Err(e) => {
                log::error!("Failed to find block object {id}: {e}",);
                return Err(DisksResponseErrorEjectFailed {
                    blockers: Vec::new(),
                });
            }
        };

        let block = match sync!(rt, object.block()) {
            Ok(block) => block,
            Err(e) => {
                log::error!("Failed to find block {id}: {e}",);
                return Err(DisksResponseErrorEjectFailed {
                    blockers: Vec::new(),
                });
            }
        };

        let drive = match sync!(rt, udisks2.drive_for_block(&block)) {
            Ok(drive) => drive,
            Err(e) => {
                log::error!("Failed to find drive for {id}: {e}");
                return Err(DisksResponseErrorEjectFailed {
                    blockers: Vec::new(),
                });
            }
        };

        let part_entries = match glob(&format!("/sys/block/{id}/{id}*")) {
            Ok(paths) => paths,
            Err(e) => {
                log::error!("Failed to find partition paths for {id}: {e}");
                return Err(DisksResponseErrorEjectFailed {
                    blockers: Vec::new(),
                });
            }
        };
        let mut part_paths = Vec::new();
        for entry in part_entries {
            match entry {
                Ok(p) => part_paths.push(p),
                Err(e) => {
                    log::error!("Failed to read partition entry for {id}: {e}");
                    return Err(DisksResponseErrorEjectFailed {
                        blockers: Vec::new(),
                    });
                }
            }
        }

        let mut auth_no_user_interaction = HashMap::new();
        auth_no_user_interaction.insert("auth.no_user_interaction", true.into());

        let mut blockers = Vec::new();
        let mut unmount_failed = false;

        for path in part_paths {
            let Some(id) = path.file_name().map(|f| f.to_string_lossy()) else {
                continue;
            };

            match unmount(
                rt,
                udisks2,
                id.as_ref(),
                &auth_no_user_interaction,
                processes,
            ) {
                Ok(()) => (),
                Err(UnmountError::Busy(mut block)) => blockers.append(&mut block),
                Err(UnmountError::Operational(msg)) => {
                    log::error!("{msg}");
                    unmount_failed = true;
                }
            }
        }
        match unmount(rt, udisks2, id, &auth_no_user_interaction, processes) {
            Ok(()) => (),
            Err(UnmountError::Busy(mut block)) => blockers.append(&mut block),
            Err(UnmountError::Operational(msg)) => {
                log::error!("{msg}");
                unmount_failed = true;
            }
        }

        if !blockers.is_empty() || unmount_failed {
            return Err(DisksResponseErrorEjectFailed { blockers });
        }

        match sync!(rt, drive.eject(auth_no_user_interaction)) {
            Ok(_) => Ok(()),
            Err(e) => {
                log::error!("Failed to eject {id}: {e}");
                Err(DisksResponseErrorEjectFailed {
                    blockers: Vec::new(),
                })
            }
        }
    }

    fn smart_data(&self, id: &str) -> Option<DiskSmartData> {
        let udisks2 = match &self.udisks2 {
            Some(udisks2) => udisks2,
            None => {
                return {
                    log::error!("No udisks2 client available while getting SMART data");
                    None
                }
            }
        };

        let rt = async_runtime();

        let drive_obj = util::object(udisks2, id).and_then(|obj| {
            sync!(rt, util::block(&obj, id)).and_then(|bp| sync!(rt, util::drive(udisks2, &bp, id)))
        })?;
        smart_data(rt, &drive_obj, id)
    }
}

enum UnmountError {
    Operational(String),
    Busy(Vec<DisksResponseErrorBlocker>),
}

fn decode_mountpoint(mp: &[u8]) -> Option<String> {
    let trimmed = mp.strip_suffix(&[0]).unwrap_or(mp);
    if trimmed.is_empty() {
        return None;
    }
    Some(String::from_utf8_lossy(trimmed).into_owned())
}

fn unmount(
    rt: &Handle,
    udisks2: &udisks2::Client,
    id: &str,
    options: &HashMap<&str, Variant>,
    processes: &Mutex<HashMap<u32, Process>>,
) -> Result<(), UnmountError> {
    let fsobject = match udisks2.object(format!("/org/freedesktop/UDisks2/block_devices/{id}",)) {
        Ok(object) => object,
        Err(e) => {
            return Err(UnmountError::Operational(format!(
                "Failed to find block device for `{id}`: {e}"
            )));
        }
    };

    let fs = match sync!(rt, fsobject.filesystem()) {
        Ok(fs) => fs,
        Err(udisks2::Error::Zbus(zbus::Error::InterfaceNotFound)) => {
            log::debug!("No filesystem interface found for `{id}`");
            return Ok(());
        }
        Err(e) => {
            return Err(UnmountError::Operational(format!(
                "Failed to query filesystem interface for `{id}`: {e}"
            )));
        }
    };

    let mountpoints = match sync!(rt, fs.mount_points()) {
        Ok(mps) => mps,
        Err(e) => {
            return Err(UnmountError::Operational(format!(
                "Failed to query mount points for `{id}`: {e}"
            )));
        }
    };
    // No mountpoints, nothing to unmount
    if mountpoints.is_empty() {
        log::debug!("No mountpoints found for `{id}`");
        return Ok(());
    }

    let unmount_err = match sync!(rt, fs.unmount(options.clone())) {
        Ok(_) => return Ok(()),
        Err(e) => {
            log::warn!("Failed to unmount `{id}`: {e}",);
            e
        }
    };

    let mountpoints = mountpoints
        .iter()
        .filter_map(|mp| decode_mountpoint(mp))
        .collect::<Vec<_>>();
    let processes = processes.lock().values().cloned().collect::<Vec<_>>();
    let mut blockers = Vec::new();

    for process in &processes {
        let mut path = ArrayString::<256>::new();

        let mut files = Vec::new();
        let mut dirs = Vec::new();

        match write!(&mut path, "/proc/{}/cwd", process.pid) {
            Ok(()) => {
                let path = path.as_str();
                if let Ok(cwd) = Path::new(path).read_link() {
                    if mountpoints.iter().any(|mp| cwd.starts_with(Path::new(mp))) {
                        dirs.push(cwd.to_string_lossy().to_string());
                    }
                }
            }
            Err(e) => {
                log::warn!("Failed to format `cwd` path: {e:?}");
                continue;
            }
        }

        path.clear();
        match write!(&mut path, "/proc/{}/fd", process.pid) {
            Ok(()) => {
                let path = path.as_str();
                if let Ok(fd_dir) = Path::new(path).read_dir() {
                    for fd in fd_dir.filter_map(Result::ok) {
                        let Ok(path) = fd.path().read_link() else {
                            continue;
                        };

                        if mountpoints
                            .iter()
                            .any(|mp| path.starts_with(Path::new(mp.as_str())))
                        {
                            files.push(path.to_string_lossy().to_string());
                        }
                    }
                }
            }
            Err(e) => {
                log::warn!("Failed to format `fd` path: {e:?}");
                continue;
            }
        }

        if !files.is_empty() || !dirs.is_empty() {
            blockers.push(DisksResponseErrorBlocker {
                pid: process.pid,
                files,
                dirs,
            });
        }
    }

    if blockers.is_empty() {
        Err(UnmountError::Operational(format!(
            "Failed to unmount `{id}` with no process blockers: {unmount_err}"
        )))
    } else {
        Err(UnmountError::Busy(blockers))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finalize_eject(
        unmount_results: Vec<Result<(), UnmountError>>,
        drive_eject_ok: bool,
    ) -> Result<(), DisksResponseErrorEjectFailed> {
        let mut blockers = Vec::new();
        let mut unmount_failed = false;
        for res in unmount_results {
            match res {
                Ok(()) => {}
                Err(UnmountError::Busy(mut b)) => blockers.append(&mut b),
                Err(UnmountError::Operational(_)) => unmount_failed = true,
            }
        }
        if !blockers.is_empty() || unmount_failed {
            return Err(DisksResponseErrorEjectFailed { blockers });
        }
        if drive_eject_ok {
            Ok(())
        } else {
            Err(DisksResponseErrorEjectFailed {
                blockers: Vec::new(),
            })
        }
    }

    #[test]
    fn decode_mountpoint_handles_empty_and_nul() {
        assert_eq!(decode_mountpoint(&[]), None);
        assert_eq!(decode_mountpoint(&[0]), None);
        assert_eq!(
            decode_mountpoint(b"/mnt/usb\0"),
            Some("/mnt/usb".to_owned())
        );
        assert_eq!(decode_mountpoint(b"/mnt/usb"), Some("/mnt/usb".to_owned()));
    }

    #[test]
    fn eject_fails_on_operational_unmount_error_without_blockers() {
        let res = finalize_eject(
            vec![Err(UnmountError::Operational("dbus err".into()))],
            true,
        );
        assert!(res.is_err());
        assert!(res.unwrap_err().blockers.is_empty());
    }

    #[test]
    fn eject_preserves_busy_blockers_and_drive_failure() {
        let busy = finalize_eject(
            vec![Err(UnmountError::Busy(vec![DisksResponseErrorBlocker {
                pid: 123,
                files: vec!["/mnt/usb/file".into()],
                dirs: Vec::new(),
            }]))],
            true,
        );
        assert_eq!(busy.unwrap_err().blockers.len(), 1);

        let drive_err = finalize_eject(vec![Ok(())], false);
        assert!(drive_err.is_err());

        let ok = finalize_eject(vec![Ok(())], true);
        assert!(ok.is_ok());
    }
}
