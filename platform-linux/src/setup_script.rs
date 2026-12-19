/* src/setup_script.rs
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

use std::fs::{DirBuilder, OpenOptions, Permissions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use which::which;

use magpie_platform::setup_script::{RunResult, ScriptName};

use crate::util::{is_snap, ELEVATION_COMMAND};

const SCRIPT_NAME: &str = "coruja-magpie-setup";
const SCRIPT_CONTENT: &str = include_str!("../bin/coruja-magpie-setup-linux");
const EXIT_STEPS_SKIPPED: i32 = 3;

pub struct SetupScript;

impl magpie_platform::setup_script::SetupScript for SetupScript {
    fn new() -> Self {
        Self
    }

    fn prepare(&self) -> Result<ScriptName, String> {
        let file = write_script()?.to_string_lossy().into_owned();
        let has_sudo = which("sudo").is_ok();

        Ok(ScriptName {
            command: manual_command(&file, false, has_sudo),
            revert_command: manual_command(&file, true, has_sudo),
            file,
        })
    }

    fn run(&self, revert: bool) -> RunResult {
        match write_script() {
            Ok(file) => run_elevated(&file, revert),
            Err(e) => RunResult::Err(e),
        }
    }

    fn open(&self) -> Result<(), String> {
        let file = write_script()?;

        let mut child = Command::new("xdg-open")
            .arg(&file)
            .stdin(Stdio::null())
            .spawn()
            .map_err(|e| format!("Failed to run xdg-open: {e}"))?;
        let _ = std::thread::Builder::new()
            .name("xdg-open-waiter".to_owned())
            .spawn(move || child.wait());

        Ok(())
    }
}

fn run_elevated(file: &Path, revert: bool) -> RunResult {
    let mut command = Command::new(ELEVATION_COMMAND[0]);
    command
        .arg(ELEVATION_COMMAND[1])
        .arg("/bin/sh")
        .arg(file)
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::piped());
    if revert {
        command.arg("--revert");
    }

    let output = match command.output() {
        Ok(out) => out,
        Err(e) => return RunResult::Err(format!("Failed to run {}: {e}", ELEVATION_COMMAND[0])),
    };

    run_result(
        output.status.code(),
        &String::from_utf8_lossy(&output.stderr),
    )
}

fn run_result(exit_code: Option<i32>, stderr: &str) -> RunResult {
    let stderr = stderr.trim();
    match exit_code {
        Some(0) => RunResult::Ok,
        Some(EXIT_STEPS_SKIPPED) if stderr.is_empty() => {
            RunResult::WithWarnings("Some setup steps were skipped".to_owned())
        }
        Some(EXIT_STEPS_SKIPPED) => RunResult::WithWarnings(stderr.to_owned()),
        _ if !stderr.is_empty() => RunResult::Err(stderr.to_owned()),
        Some(code) => RunResult::Err(format!("The setup script exited with status {code}")),
        None => RunResult::Err("The setup script was terminated by a signal".to_owned()),
    }
}

fn manual_command(file: &str, revert: bool, has_sudo: bool) -> String {
    let script = if revert {
        format!("sh {} --revert", shell_quote(file))
    } else {
        format!("sh {}", shell_quote(file))
    };

    if has_sudo {
        format!("sudo {script}")
    } else {
        format!("su -c {}", shell_quote(&script))
    }
}

fn shell_quote(value: &str) -> String {
    let is_plain = |b: u8| b.is_ascii_alphanumeric() || b"/._-".contains(&b);
    if !value.is_empty() && value.bytes().all(is_plain) {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', r"'\''"))
    }
}

fn write_script() -> Result<PathBuf, String> {
    if is_snap() {
        return Err("The additional setup is not available in the Snap package".to_owned());
    }

    write_script_in(&script_dir()?)
}

fn write_script_in(dir: &Path) -> Result<PathBuf, String> {
    let path = dir.join(SCRIPT_NAME);
    static WRITE_COUNT: AtomicU64 = AtomicU64::new(0);
    let write = WRITE_COUNT.fetch_add(1, Ordering::Relaxed);
    let staging = dir.join(format!(".{SCRIPT_NAME}.{}.{write}", std::process::id()));

    let _ = std::fs::remove_file(&staging);
    let written = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(&staging)
        .and_then(|mut file| file.write_all(SCRIPT_CONTENT.as_bytes()))
        .and_then(|()| std::fs::rename(&staging, &path));
    if let Err(e) = written {
        let _ = std::fs::remove_file(&staging);
        return Err(format!("Failed to write `{}`: {e}", path.display()));
    }

    Ok(path)
}

fn script_dir() -> Result<PathBuf, String> {
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("missioncenter"));
    let temp_dir = Some(std::env::temp_dir())
        .filter(|dir| dir.is_absolute())
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join(format!("missioncenter-{}", current_uid()));

    let mut error = String::new();
    for dir in runtime_dir.into_iter().chain([temp_dir]) {
        match ensure_private_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) => {
                log::warn!("Not using `{}` for the setup script: {e}", dir.display());
                error = e;
            }
        }
    }

    Err(error)
}

fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    // Make sure other users are not able to rename or replace `dir` inside its parent
    ensure_protected_parent(dir)?;

    match DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("Failed to create `{}`: {e}", dir.display())),
    }

    let metadata = std::fs::symlink_metadata(dir)
        .map_err(|e| format!("Failed to inspect `{}`: {e}", dir.display()))?;
    if !metadata.is_dir() {
        return Err(format!("`{}` is not a directory", dir.display()));
    }
    if metadata.uid() != current_uid() {
        return Err(format!("`{}` is owned by another user", dir.display()));
    }
    if metadata.mode() & 0o077 != 0 {
        std::fs::set_permissions(dir, Permissions::from_mode(0o700))
            .map_err(|e| format!("Failed to make `{}` private: {e}", dir.display()))?;
    }

    Ok(())
}

fn ensure_protected_parent(dir: &Path) -> Result<(), String> {
    let parent = dir
        .parent()
        .ok_or_else(|| format!("`{}` has no parent directory", dir.display()))?;
    let metadata = std::fs::metadata(parent)
        .map_err(|e| format!("Failed to inspect `{}`: {e}", parent.display()))?;

    let owner = metadata.uid();
    let writable_by_others = metadata.mode() & 0o022 != 0;
    let sticky = metadata.mode() & 0o1000 != 0;
    if (owner != current_uid() && owner != 0) || (writable_by_others && !sticky) {
        return Err(format!(
            "`{}` can be modified by other users",
            parent.display()
        ));
    }

    Ok(())
}

fn current_uid() -> u32 {
    unsafe { libc::getuid() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "magpie-setup-script-test-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, Permissions::from_mode(0o700)).unwrap();
        dir
    }

    #[test]
    fn script_avoids_paths_rewritten_by_appimage_tooling() {
        assert!(!SCRIPT_CONTENT.contains("/usr/share"));
        assert!(!SCRIPT_CONTENT.contains("/usr/lib"));
    }

    #[test]
    fn script_exits_with_steps_skipped_code() {
        assert!(SCRIPT_CONTENT.contains(&format!("exit {EXIT_STEPS_SKIPPED}\n")));
    }

    #[test]
    fn script_ignores_caller_path() {
        assert!(!SCRIPT_CONTENT.contains("$PATH"));
        assert!(SCRIPT_CONTENT.contains("\nPATH=/usr/local/sbin:"));
    }

    #[test]
    fn run_result_maps_exit_codes() {
        assert_eq!(run_result(Some(0), "noise\n"), RunResult::Ok);
        assert_eq!(
            run_result(Some(EXIT_STEPS_SKIPPED), "nethogs was not found.\n"),
            RunResult::WithWarnings("nethogs was not found.".to_owned())
        );
        assert_eq!(
            run_result(Some(EXIT_STEPS_SKIPPED), " \n"),
            RunResult::WithWarnings("Some setup steps were skipped".to_owned())
        );
        assert_eq!(
            run_result(Some(126), "Request dismissed\n"),
            RunResult::Err("Request dismissed".to_owned())
        );
        assert_eq!(
            run_result(Some(1), ""),
            RunResult::Err("The setup script exited with status 1".to_owned())
        );
        assert_eq!(
            run_result(None, ""),
            RunResult::Err("The setup script was terminated by a signal".to_owned())
        );
    }

    #[test]
    fn shell_quote_only_quotes_when_needed() {
        assert_eq!(
            shell_quote("/run/user/1000/x-y_z.sh"),
            "/run/user/1000/x-y_z.sh"
        );
        assert_eq!(shell_quote("/tmp/a b"), "'/tmp/a b'");
        assert_eq!(shell_quote("/tmp/it's"), r"'/tmp/it'\''s'");
        assert_eq!(shell_quote(""), "''");
    }

    #[test]
    fn manual_command_uses_sudo_or_su() {
        let file = "/run/user/1000/missioncenter/coruja-magpie-setup";
        assert_eq!(manual_command(file, false, true), format!("sudo sh {file}"));
        assert_eq!(
            manual_command(file, true, true),
            format!("sudo sh {file} --revert")
        );
        assert_eq!(
            manual_command(file, false, false),
            format!("su -c 'sh {file}'")
        );
        assert_eq!(
            manual_command("/tmp/a b", true, false),
            r"su -c 'sh '\''/tmp/a b'\'' --revert'"
        );
    }

    #[test]
    fn ensure_private_dir_creates_dir() {
        let base = scratch_dir("create");
        let dir = base.join("missioncenter");

        assert_eq!(ensure_private_dir(&dir), Ok(()));
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        assert_eq!(ensure_private_dir(&dir), Ok(()));

        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn ensure_private_dir_makes_own_dir_private() {
        let base = scratch_dir("shared");
        let dir = base.join("missioncenter");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, Permissions::from_mode(0o775)).unwrap();

        assert_eq!(ensure_private_dir(&dir), Ok(()));
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);

        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn write_script_in_leaves_open_copies_untouched() {
        let dir = scratch_dir("rename");
        let path = dir.join(SCRIPT_NAME);
        std::fs::write(&path, "old content").unwrap();
        let mut reader = std::fs::File::open(&path).unwrap();

        assert_eq!(write_script_in(&dir), Ok(path.clone()));

        let mut old = String::new();
        std::io::Read::read_to_string(&mut reader, &mut old).unwrap();
        assert_eq!(old, "old content");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), SCRIPT_CONTENT);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn write_script_in_allows_concurrent_writers() {
        let dir = scratch_dir("concurrent");

        std::thread::scope(|s| {
            let writers: Vec<_> = (0..8)
                .map(|_| s.spawn(|| (0..50).map(|_| write_script_in(&dir)).collect::<Vec<_>>()))
                .collect();
            for writer in writers {
                for result in writer.join().unwrap() {
                    assert_eq!(result, Ok(dir.join(SCRIPT_NAME)));
                }
            }
        });

        let path = dir.join(SCRIPT_NAME);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), SCRIPT_CONTENT);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn write_script_in_replaces_symlink_without_following_it() {
        let dir = scratch_dir("file-symlink");
        let target = dir.join("target");
        std::fs::write(&target, "target content").unwrap();
        let path = dir.join(SCRIPT_NAME);
        std::os::unix::fs::symlink(&target, &path).unwrap();

        assert_eq!(write_script_in(&dir), Ok(path.clone()));

        assert!(std::fs::symlink_metadata(&path).unwrap().is_file());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), SCRIPT_CONTENT);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "target content");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ensure_private_dir_rejects_symlink() {
        let base = scratch_dir("symlink");
        let target = base.join("target");
        DirBuilder::new().mode(0o700).create(&target).unwrap();
        let link = base.join("missioncenter");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        assert!(ensure_private_dir(&link).is_err());

        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn ensure_private_dir_rejects_parent_writable_by_others() {
        let base = scratch_dir("open-parent");
        let dir = base.join("missioncenter");

        for mode in [0o777, 0o770, 0o702] {
            std::fs::set_permissions(&base, Permissions::from_mode(mode)).unwrap();
            assert!(ensure_private_dir(&dir).is_err(), "mode {mode:o}");
            assert!(!dir.exists(), "mode {mode:o}");
        }

        std::fs::set_permissions(&base, Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn ensure_private_dir_accepts_sticky_shared_parent() {
        let base = scratch_dir("sticky-parent");
        std::fs::set_permissions(&base, Permissions::from_mode(0o1777)).unwrap();
        let dir = base.join("missioncenter");

        assert_eq!(ensure_private_dir(&dir), Ok(()));

        std::fs::set_permissions(&base, Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_dir_all(&base).unwrap();
    }
}
