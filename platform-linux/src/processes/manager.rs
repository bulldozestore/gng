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
    elevated_signals: Sender<(Vec<(u32, u64)>, c_int)>,
}

fn read_proc_starttime(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_proc_starttime(&stat)
}

fn parse_proc_starttime(stat: &str) -> Option<u64> {
    let rparen = stat.rfind(')')?;
    let after = stat.get(rparen + 2..)?;
    after.split_ascii_whitespace().nth(19)?.parse::<u64>().ok()
}

trait SignalOps {
    fn read_starttime(&self, pid: u32) -> Option<u64>;
    fn pidfd_open(&self, pid: i32) -> Result<c_int, i32>;
    fn pidfd_send_signal(&self, pidfd: c_int, signal: c_int) -> Result<(), i32>;
    fn pidfd_close(&self, pidfd: c_int);
}

struct OsSignalOps;

impl SignalOps for OsSignalOps {
    fn read_starttime(&self, pid: u32) -> Option<u64> {
        read_proc_starttime(pid)
    }

    fn pidfd_open(&self, pid: i32) -> Result<c_int, i32> {
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0 as libc::c_uint) as c_int };
        if fd >= 0 {
            Ok(fd)
        } else {
            Err(std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EINVAL))
        }
    }

    fn pidfd_send_signal(&self, pidfd: c_int, signal: c_int) -> Result<(), i32> {
        let r = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                pidfd,
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0 as libc::c_uint,
            ) as c_int
        };
        if r == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EINVAL))
        }
    }

    fn pidfd_close(&self, pidfd: c_int) {
        unsafe {
            libc::close(pidfd);
        }
    }
}

fn send_signal_pidfd_with_ops(
    ops: &dyn SignalOps,
    pid: i32,
    signal: c_int,
    expected_start: u64,
) -> i32 {
    let pidfd = match ops.pidfd_open(pid) {
        Ok(fd) => fd,
        Err(err) => return err,
    };

    let ret = if ops.read_starttime(pid as u32) == Some(expected_start) {
        match ops.pidfd_send_signal(pidfd, signal) {
            Ok(()) => 0,
            Err(err) => err,
        }
    } else {
        libc::ESRCH
    };

    ops.pidfd_close(pidfd);
    ret
}

fn send_signals_with_ops(
    ops: &dyn SignalOps,
    targets: &[(u32, u64)],
    signal: c_int,
) -> Vec<(u32, u64)> {
    let mut denied = Vec::new();

    for &(pid, expected_start) in targets {
        // PID 0 and values above i32::MAX would turn into process group or
        // "every process" targets once passed to syscalls.
        let Some(raw_pid) = i32::try_from(pid).ok().filter(|p| *p > 0) else {
            log::warn!("Refusing to send signal {signal} to invalid PID {pid}");
            continue;
        };

        match send_signal_pidfd_with_ops(ops, raw_pid, signal, expected_start) {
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

/// Entrypoint invoked under `pkexec` so PID identity verification and
/// `pidfd_send_signal` execute atomically inside the privileged process.
pub fn send_verified_signals_cli(signal: c_int, raw_targets: &[String]) -> Result<(), String> {
    if signal <= 0 {
        return Err(format!("Invalid signal number: {signal}"));
    }

    let mut targets = Vec::with_capacity(raw_targets.len());
    for entry in raw_targets {
        let Some((pid_str, start_str)) = entry.split_once(':') else {
            return Err(format!("Invalid target format `{entry}`"));
        };
        let pid = pid_str
            .parse::<u32>()
            .map_err(|_| format!("Invalid PID in `{entry}`"))?;
        let start = start_str
            .parse::<u64>()
            .map_err(|_| format!("Invalid starttime in `{entry}`"))?;
        targets.push((pid, start));
    }

    let ops = OsSignalOps;
    let remaining = send_signals_with_ops(&ops, &targets, signal);
    if !remaining.is_empty() {
        return Err(format!(
            "Permission denied for {} target(s) even with elevation",
            remaining.len()
        ));
    }
    Ok(())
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
    fn capture_targets_with_ops(ops: &dyn SignalOps, pids: &[u32]) -> Vec<(u32, u64)> {
        pids.iter()
            .filter_map(|&pid| {
                let Some(start) = ops.read_starttime(pid) else {
                    log::warn!("Refusing to signal PID {pid}: could not verify /proc starttime");
                    return None;
                };
                Some((pid, start))
            })
            .collect()
    }

    fn send_signal(&self, pids: Vec<u32>, signal: c_int) {
        let ops = OsSignalOps;
        let targets = Self::capture_targets_with_ops(&ops, &pids);
        if targets.is_empty() {
            return;
        }
        let denied = send_signals_with_ops(&ops, &targets, signal);
        if !denied.is_empty() {
            log::warn!("Permission denied sending signal {signal} to {denied:?}, trying elevated");
            self.send_elevated_signals(denied, signal);
        }
    }

    fn send_elevated_signals(&self, pids: Vec<(u32, u64)>, signal: c_int) {
        if let Err(error) = self.elevated_signals.send((pids, signal)) {
            log::error!("Failed to queue elevated signal: {error}");
        }
    }

    fn run_elevated_signals(receiver: Receiver<(Vec<(u32, u64)>, c_int)>) {
        let ops = OsSignalOps;
        for (targets, signal) in receiver {
            let targets = send_signals_with_ops(&ops, &targets, signal);
            let verified_targets: Vec<String> = targets
                .into_iter()
                .filter(|(pid, expected)| ops.read_starttime(*pid) == Some(*expected))
                .map(|(pid, expected)| format!("{pid}:{expected}"))
                .collect();
            if verified_targets.is_empty() {
                continue;
            }

            let exe = match std::env::current_exe() {
                Ok(path) => path,
                Err(error) => {
                    log::error!(
                        "Cannot invoke elevated signal helper without current_exe: {error}"
                    );
                    continue;
                }
            };

            let mut cmd = Command::new(ELEVATION_COMMAND[0]);
            cmd.arg(ELEVATION_COMMAND[1])
                .arg(exe)
                .arg("--signal")
                .arg(signal.to_string());
            for target in &verified_targets {
                cmd.arg("--target").arg(target);
            }

            match cmd.status() {
                Ok(status) if !status.success() => {
                    if status.code() == Some(126) {
                        log::debug!("Elevation password prompt dismissed");
                    } else {
                        log::warn!("Elevated signal helper exited with {status}");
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    struct MockOps {
        starttimes: HashMap<u32, Option<u64>>,
        pidfd_open_res: HashMap<i32, Result<c_int, i32>>,
        pidfd_send_res: HashMap<c_int, Result<(), i32>>,
        sent: RefCell<Vec<(c_int, c_int)>>,
        closed: RefCell<Vec<c_int>>,
    }

    impl MockOps {
        fn new() -> Self {
            Self {
                starttimes: HashMap::new(),
                pidfd_open_res: HashMap::new(),
                pidfd_send_res: HashMap::new(),
                sent: RefCell::new(Vec::new()),
                closed: RefCell::new(Vec::new()),
            }
        }
    }

    impl SignalOps for MockOps {
        fn read_starttime(&self, pid: u32) -> Option<u64> {
            self.starttimes.get(&pid).cloned().flatten()
        }

        fn pidfd_open(&self, pid: i32) -> Result<c_int, i32> {
            self.pidfd_open_res
                .get(&pid)
                .cloned()
                .unwrap_or(Err(libc::ESRCH))
        }

        fn pidfd_send_signal(&self, pidfd: c_int, signal: c_int) -> Result<(), i32> {
            self.sent.borrow_mut().push((pidfd, signal));
            self.pidfd_send_res.get(&pidfd).cloned().unwrap_or(Ok(()))
        }

        fn pidfd_close(&self, pidfd: c_int) {
            self.closed.borrow_mut().push(pidfd);
        }
    }

    #[test]
    fn rejects_invalid_and_out_of_range_pids() {
        let ops = MockOps::new();
        let denied = send_signals_with_ops(&ops, &[(0, 100), (u32::MAX, 100)], libc::SIGTERM);
        assert!(denied.is_empty());
        assert!(ops.sent.borrow().is_empty());
    }

    #[test]
    fn rejects_missing_proc_starttime_never_wildcard() {
        let mut ops = MockOps::new();
        ops.starttimes.insert(42, None);
        let targets = ProcessManager::capture_targets_with_ops(&ops, &[42]);
        assert!(targets.is_empty());
    }

    #[test]
    fn rejects_pid_reuse_with_different_starttime() {
        let mut ops = MockOps::new();
        ops.pidfd_open_res.insert(42, Ok(7));
        ops.starttimes.insert(42, Some(999));
        let denied = send_signals_with_ops(&ops, &[(42, 100)], libc::SIGTERM);
        assert!(denied.is_empty());
        assert!(ops.sent.borrow().is_empty());
        assert_eq!(*ops.closed.borrow(), vec![7]);
    }

    #[test]
    fn pidfd_open_unavailable_fails_without_kill_fallback() {
        let mut ops = MockOps::new();
        ops.pidfd_open_res.insert(42, Err(libc::ENOSYS));
        ops.starttimes.insert(42, Some(100));
        let denied = send_signals_with_ops(&ops, &[(42, 100)], libc::SIGTERM);
        assert!(denied.is_empty());
        assert!(ops.sent.borrow().is_empty());
    }

    #[test]
    fn nonexistent_pid_and_exited_mid_signal() {
        let mut ops = MockOps::new();
        ops.pidfd_open_res.insert(404, Err(libc::ESRCH));
        ops.pidfd_open_res.insert(55, Ok(9));
        ops.starttimes.insert(55, Some(100));
        ops.pidfd_send_res.insert(9, Err(libc::ESRCH));
        let denied = send_signals_with_ops(&ops, &[(404, 10), (55, 100)], libc::SIGTERM);
        assert!(denied.is_empty());
        assert_eq!(*ops.closed.borrow(), vec![9]);
    }

    #[test]
    fn eperm_forwards_to_elevated_and_verifies_identity() {
        let mut ops = MockOps::new();
        ops.pidfd_open_res.insert(77, Ok(11));
        ops.starttimes.insert(77, Some(500));
        ops.pidfd_send_res.insert(11, Err(libc::EPERM));
        let denied = send_signals_with_ops(&ops, &[(77, 500)], libc::SIGTERM);
        assert_eq!(denied, vec![(77, 500)]);

        // Simulate identity changing before elevated execution
        ops.starttimes.insert(77, Some(501));
        let denied_after = send_signals_with_ops(&ops, &denied, libc::SIGTERM);
        assert!(denied_after.is_empty());
        assert_eq!(ops.sent.borrow().len(), 1);
    }
}
