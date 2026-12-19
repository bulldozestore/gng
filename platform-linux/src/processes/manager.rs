/* src/processes/manager.rs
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

use std::process::Command;
use std::sync::mpsc::{self, Receiver, Sender};

use libc::c_int;

use crate::util::ELEVATION_COMMAND;

pub struct ProcessManager {
    elevated_signals: Sender<(Vec<(u32, Option<u64>)>, c_int)>,
}

fn read_proc_starttime(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rparen = stat.rfind(')')?;
    let after = stat.get(rparen + 2..)?;
    after.split_ascii_whitespace().nth(19)?.parse::<u64>().ok()
}

fn send_signal_pidfd_or_kill(pid: i32, signal: c_int, expected_start: Option<u64>) -> i32 {
    unsafe {
        let pidfd = libc::syscall(libc::SYS_pidfd_open, pid, 0 as libc::c_uint) as c_int;
        if pidfd >= 0 {
            let still_matches = match expected_start {
                Some(expected) => read_proc_starttime(pid as u32) == Some(expected),
                None => true,
            };
            let ret = if still_matches {
                let r = libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    pidfd,
                    signal,
                    std::ptr::null::<libc::siginfo_t>(),
                    0 as libc::c_uint,
                ) as c_int;
                if r == 0 {
                    0
                } else {
                    std::io::Error::last_os_error()
                        .raw_os_error()
                        .unwrap_or(libc::EINVAL)
                }
            } else {
                libc::ESRCH
            };
            libc::close(pidfd);
            return ret;
        }
    }

    if let Some(expected) = expected_start {
        if read_proc_starttime(pid as u32) != Some(expected) {
            return libc::ESRCH;
        }
    }
    if unsafe { libc::kill(pid, signal) } == 0 {
        0
    } else {
        std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EINVAL)
    }
}

impl magpie_platform::processes::ProcessManager for ProcessManager {
    fn new() -> Self
    where
        Self: Sized,
    {
        let (elevated_signals, receiver) = mpsc::channel();

        if let Err(error) = std::thread::Builder::new()
            .name("elevated-signals".to_owned())
            .spawn(move || Self::run_elevated_signals(receiver))
        {
            log::error!("Failed to spawn elevated signal thread: {error}");
        }

        Self { elevated_signals }
    }

    fn terminate_processes(&self, pids: Vec<u32>) {
        self.send_signal(pids, libc::SIGTERM);
    }

    fn kill_processes(&self, pids: Vec<u32>) {
        self.send_signal(pids, libc::SIGKILL);
    }

    fn interrupt_processes(&self, pids: Vec<u32>) {
        self.send_signal(pids, libc::SIGINT);
    }

    fn signal_user_one_processes(&self, pids: Vec<u32>) {
        self.send_signal(pids, libc::SIGUSR1);
    }

    fn signal_user_two_processes(&self, pids: Vec<u32>) {
        self.send_signal(pids, libc::SIGUSR2);
    }

    fn hangup_processes(&self, pids: Vec<u32>) {
        self.send_signal(pids, libc::SIGHUP);
    }

    fn continue_processes(&self, pids: Vec<u32>) {
        self.send_signal(pids, libc::SIGCONT);
    }

    fn suspend_processes(&self, pids: Vec<u32>) {
        self.send_signal(pids, libc::SIGSTOP);
    }
}

impl ProcessManager {
    fn send_signal(&self, pids: Vec<u32>, signal: c_int) {
        let targets: Vec<(u32, Option<u64>)> = pids
            .iter()
            .map(|&pid| (pid, read_proc_starttime(pid)))
            .collect();
        let denied = Self::send_signals(&targets, signal);
        if !denied.is_empty() {
            log::warn!("Permission denied sending signal {signal} to {denied:?}, trying elevated");
            self.send_elevated_signals(denied, signal);
        }
    }

    fn send_signals(targets: &[(u32, Option<u64>)], signal: c_int) -> Vec<(u32, Option<u64>)> {
        let mut denied = Vec::new();

        for &(pid, expected_start) in targets {
            // PID 0 and values above i32::MAX would turn into process group or
            // "every process" targets once passed to kill(2).
            let Some(raw_pid) = i32::try_from(pid).ok().filter(|p| *p > 0) else {
                log::warn!("Refusing to send signal {signal} to invalid PID {pid}");
                continue;
            };

            match send_signal_pidfd_or_kill(raw_pid, signal, expected_start) {
                0 => continue,
                libc::EPERM => denied.push((pid, expected_start)),
                libc::ESRCH => {
                    log::debug!("Process {pid} exited or PID reused before signal {signal}");
                }
                err => log::warn!("Failed to send signal {signal} to {pid}: errno {err}"),
            }
        }

        denied
    }

    fn send_elevated_signals(&self, pids: Vec<(u32, Option<u64>)>, signal: c_int) {
        if let Err(error) = self.elevated_signals.send((pids, signal)) {
            log::error!("Failed to queue elevated signal: {error}");
        }
    }

    fn run_elevated_signals(receiver: Receiver<(Vec<(u32, Option<u64>)>, c_int)>) {
        for (targets, signal) in receiver {
            let targets = Self::send_signals(&targets, signal);
            let verified_pids: Vec<u32> = targets
                .into_iter()
                .filter(|(pid, expected)| match expected {
                    Some(exp) => read_proc_starttime(*pid) == Some(*exp),
                    None => true,
                })
                .map(|(pid, _)| pid)
                .collect();
            if verified_pids.is_empty() {
                continue;
            }

            let status = Command::new(ELEVATION_COMMAND[0])
                .arg(ELEVATION_COMMAND[1])
                .arg("kill")
                .arg(format!("-{}", signal))
                .args(verified_pids.iter().map(|pid| pid.to_string()))
                .status();

            match status {
                Ok(status) if !status.success() => {
                    if status.code() == Some(126) {
                        log::debug!("Elevation password prompt dismissed");
                    } else {
                        log::warn!("Elevated kill exited with {status}");
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    log::error!("Failed to send elevated signal command: {error}");
                }
            }
        }
    }
}
