//! How the tests find, freeze and end the Claude Code processes of their own `cielr`.

use std::path::Path;

#[cfg(unix)]
pub use os::terminate;
pub use os::{children, freeze, group, kill, runs};

#[cfg(target_os = "linux")]
mod os {
    use std::fs;

    use super::Path;

    /// The number after `pid (name) state` at `field` of each process's `stat`, with its id.
    fn stats(field: usize) -> impl Iterator<Item = (u32, u32)> {
        fs::read_dir("/proc").unwrap().filter_map(move |entry| {
            let id: u32 = entry.ok()?.file_name().to_str()?.parse().ok()?;
            let stat = fs::read_to_string(format!("/proc/{id}/stat")).ok()?;
            let (_, fields) = stat.rsplit_once(") ")?;
            Some((id, fields.split(' ').nth(field)?.parse().ok()?))
        })
    }

    /// The ids of the processes `parent` started from `program`.
    pub fn children(parent: u32, program: &Path) -> Vec<u32> {
        let from_program =
            |id: &u32| fs::read_link(format!("/proc/{id}/exe")).is_ok_and(|exe| exe == program);
        let ids = stats(1).filter(|(_, its_parent)| *its_parent == parent);
        ids.map(|(id, _)| id).filter(from_program).collect()
    }

    /// The ids of the processes in the group that `leader` leads or led.
    pub fn group(leader: u32) -> Vec<u32> {
        let ids = stats(2).filter(|(_, group)| *group == leader);
        ids.map(|(id, _)| id).collect()
    }

    pub fn runs(process: u32) -> bool {
        fs::exists(format!("/proc/{process}")).unwrap()
    }

    pub fn kill(process: u32) {
        signal("-KILL", process);
    }

    pub fn freeze(process: u32) {
        signal("-STOP", process);
    }

    pub fn terminate(process: u32) {
        signal("-TERM", process);
    }

    fn signal(name: &str, process: u32) {
        let sent = std::process::Command::new("kill")
            .args([name, &process.to_string()])
            .status();
        assert!(sent.unwrap().success());
    }
}

#[cfg(windows)]
mod os {
    use std::mem::{size_of, zeroed};

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SUSPEND_RESUME, PROCESS_TERMINATE, TerminateProcess,
    };

    use super::Path;
    use crate::tools::test_support::{created, dead};

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtSuspendProcess(process: HANDLE) -> i32;
    }

    /// Each process: its id, its parent's, and the file name of its program.
    fn all() -> Vec<(u32, u32, String)> {
        let mut found = Vec::new();
        // SAFETY: plain Win32 calls on a handle this function owns.
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            assert_ne!(snapshot, INVALID_HANDLE_VALUE);
            let mut entry: PROCESSENTRY32W = zeroed();
            entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
            let mut more = Process32FirstW(snapshot, &mut entry) != 0;
            while more {
                let name = entry.szExeFile.iter().take_while(|c| **c != 0);
                let name = String::from_utf16_lossy(&name.copied().collect::<Vec<_>>());
                found.push((entry.th32ProcessID, entry.th32ParentProcessID, name));
                more = Process32NextW(snapshot, &mut entry) != 0;
            }
            CloseHandle(snapshot);
        }
        found
    }

    /// Whether `parent` started the process `id` that names it as its parent. Windows gives the id
    /// of a parent that is gone to a new process, which then started later than its "child".
    fn started(parent: u32, id: u32) -> bool {
        matches!((created(parent), created(id)), (Some(parent), Some(id)) if parent <= id)
    }

    /// The ids of the processes `parent` started from `program`.
    pub fn children(parent: u32, program: &Path) -> Vec<u32> {
        let program = program.file_name().unwrap().to_str().unwrap();
        let ids = all().into_iter().filter(|(id, its_parent, name)| {
            *its_parent == parent && name.eq_ignore_ascii_case(program) && started(parent, *id)
        });
        ids.map(|(id, ..)| id).collect()
    }

    /// The ids of `leader` and of all it started that still run. Windows forgets who started what
    /// once a process in between is gone, so call it while `leader` runs.
    pub fn group(leader: u32) -> Vec<u32> {
        let all = all();
        let mut group = vec![leader];
        let mut at = 0;
        while let Some(parent) = group.get(at).copied() {
            let named = all
                .iter()
                .filter(|(_, its_parent, _)| *its_parent == parent);
            let new: Vec<u32> = (named.map(|(id, ..)| *id))
                .filter(|id| !group.contains(id) && started(parent, *id))
                .collect();
            group.extend(new);
            at += 1;
        }
        group
    }

    pub fn runs(process: u32) -> bool {
        !dead(process)
    }

    pub fn kill(process: u32) {
        // SAFETY: plain Win32 calls on a handle this function owns.
        unsafe {
            let handle = OpenProcess(PROCESS_TERMINATE, 0, process);
            assert!(!handle.is_null());
            assert_ne!(TerminateProcess(handle, 1), 0);
            CloseHandle(handle);
        }
    }

    pub fn freeze(process: u32) {
        // SAFETY: plain Win32 calls on a handle this function owns.
        unsafe {
            let handle = OpenProcess(PROCESS_SUSPEND_RESUME, 0, process);
            assert!(!handle.is_null());
            assert_eq!(NtSuspendProcess(handle), 0);
            CloseHandle(handle);
        }
    }
}
