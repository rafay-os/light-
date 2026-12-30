//! LiteCleaner: run setup.exe once to install it into shell:startup.
//! `setup.exe /uninstall` removes it.
#![windows_subsystem = "windows"]
#![allow(non_snake_case)]

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use std::{env, fs, process, thread};

const MIN_FILE_AGE_SECS: u64 = 3600;
const INTERVAL: Duration = Duration::from_secs(30 * 60);
const TRIM_RAM: bool = true;
const RAM_LIMIT_PERCENT: u32 = 80;
const TRIM_MIN_BYTES: usize = 100 * 1024 * 1024;
const INSTALLED_NAME: &str = "LiteCleaner.exe";
const BROWSERS: [(&str, &str); 3] = [
    ("chrome.exe", r"Google\Chrome\User Data"),
    ("brave.exe", r"BraveSoftware\Brave-Browser\User Data"),
    ("msedge.exe", r"Microsoft\Edge\User Data"),
];

// ---- Win32 declarations ----
type Handle = *mut c_void;

#[repr(C)]
struct ProcessEntry {
    dwSize: u32,
    cntUsage: u32,
    th32ProcessID: u32,
    th32DefaultHeapID: usize,
    th32ModuleID: u32,
    cntThreads: u32,
    th32ParentProcessID: u32,
    pcPriClassBase: i32,
    dwFlags: u32,
    szExeFile: [u16; 260],
}

#[repr(C)]
struct MemoryStatus {
    dwLength: u32,
    dwMemoryLoad: u32,
    sizes: [u64; 7],
}

#[repr(C)]
struct MemoryCounters {
    cb: u32,
    PageFaultCount: u32,
    PeakWorkingSetSize: usize,
    WorkingSetSize: usize,
    rest: [usize; 6],
}

#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq)]
struct FileTime {
    low: u32,
    high: u32,
}

#[link(name = "kernel32")]
extern "system" {
    fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> Handle;
    fn Process32FirstW(snap: Handle, entry: *mut ProcessEntry) -> i32;
    fn Process32NextW(snap: Handle, entry: *mut ProcessEntry) -> i32;
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
    fn TerminateProcess(process: Handle, code: u32) -> i32;
    fn WaitForSingleObject(handle: Handle, ms: u32) -> u32;
    fn CloseHandle(handle: Handle) -> i32;
    fn GetProcessTimes(p: Handle, c: *mut FileTime, e: *mut FileTime, k: *mut FileTime, u: *mut FileTime) -> i32;
    fn GlobalMemoryStatusEx(status: *mut MemoryStatus) -> i32;
    fn K32GetProcessMemoryInfo(p: Handle, counters: *mut MemoryCounters, cb: u32) -> i32;
    fn K32EmptyWorkingSet(p: Handle) -> i32;
    fn CreateMutexW(attrs: *const c_void, owner: i32, name: *const u16) -> Handle;
    fn GetLastError() -> u32;
    fn GetCurrentProcess() -> Handle;
    fn SetPriorityClass(process: Handle, class: u32) -> i32;
}

#[link(name = "user32")]
extern "system" {
    fn GetForegroundWindow() -> Handle;
    fn GetWindowThreadProcessId(window: Handle, pid: *mut u32) -> u32;
    fn MessageBoxW(window: Handle, text: *const u16, title: *const u16, flags: u32) -> i32;
}

const SNAP_PROCESS: u32 = 0x2;
const PROCESS_TERMINATE: u32 = 0x0001;
const PROCESS_SET_QUOTA: u32 = 0x0100;
const PROCESS_QUERY_LIMITED: u32 = 0x1000;
const SYNCHRONIZE: u32 = 0x0010_0000;
const BACKGROUND_MODE: u32 = 0x0010_0000;
const ALREADY_EXISTS: u32 = 183;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn message(text: &str) {
    let (text, title) = (wide(text), wide("LiteCleaner"));
    unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), 0x40) };
}

/// (pid, lowercase exe name) for every running process.
fn processes() -> Option<Vec<(u32, String)>> {
    unsafe {
        let snap = CreateToolhelp32Snapshot(SNAP_PROCESS, 0);
        if snap as isize == -1 {
            return None;
        }
        let mut entry: ProcessEntry = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<ProcessEntry>() as u32;
        let mut list = Vec::new();
        let mut ok = Process32FirstW(snap, &mut entry);
        while ok != 0 {
            let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(260);
            let name = String::from_utf16_lossy(&entry.szExeFile[..len]).to_lowercase();
            list.push((entry.th32ProcessID, name));
            ok = Process32NextW(snap, &mut entry);
        }
        CloseHandle(snap);
        Some(list)
    }
}

// ---- Cleaning ----
/// True only if both the created and modified times are at least `min_age` old.
/// Extracted files often keep an old modified time, so checking one is not enough.
fn old_enough(meta: &fs::Metadata, min_age: Duration) -> bool {
    let Ok(modified) = meta.modified() else { return false };
    let newest = meta.created().map_or(modified, |c| c.max(modified));
    SystemTime::now().duration_since(newest).is_ok_and(|age| age >= min_age)
}

/// Deletes old files below `dir`. Links and junctions are never followed.
/// Every error (locked, in use, access denied) is skipped silently.
fn clean(dir: &Path, min_age: Duration, remove_empty_dirs: bool, depth: u32) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_symlink() {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = entry.metadata() else { continue };
        if kind.is_dir() {
            if depth < 32 {
                let was_old = old_enough(&meta, min_age);
                clean(&path, min_age, remove_empty_dirs, depth + 1);
                if remove_empty_dirs && was_old {
                    let _ = fs::remove_dir(&path); // fails unless empty
                }
            }
        } else if old_enough(&meta, min_age) {
            let _ = fs::remove_file(&path);
        }
    }
}
// ---- End cleaning ----

fn clean_all() {
    let Some(local) = env::var_os("LOCALAPPDATA").map(PathBuf::from) else { return };
    let min_age = Duration::from_secs(MIN_FILE_AGE_SECS);
    clean(&local.join("Temp"), min_age, true, 0);

    // If the process list is unavailable, leave browser caches alone.
    let Some(running) = processes() else { return };
    for (exe, user_data) in BROWSERS {
        if running.iter().any(|(_, name)| name == exe) {
            continue; // never touch the cache of an open browser
        }
        let root = local.join(user_data);
        for shared in ["ShaderCache", "GrShaderCache"] {
            clean(&root.join(shared), min_age, false, 0);
        }
        let Ok(entries) = fs::read_dir(&root) else { continue };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name == "Default" || name == "Guest Profile" || name.starts_with("Profile ") {
                for cache in ["Cache", "Code Cache", "GPUCache"] {
                    clean(&entry.path().join(cache), min_age, false, 0);
                }
            }
        }
    }
}

// ---- RAM trimming ----
fn memory_load() -> u32 {
    unsafe {
        let mut s: MemoryStatus = std::mem::zeroed();
        s.dwLength = std::mem::size_of::<MemoryStatus>() as u32;
        if GlobalMemoryStatusEx(&mut s) != 0 { s.dwMemoryLoad } else { 0 }
    }
}

/// Total CPU time (kernel, user) used so far by a process.
unsafe fn cpu_time(process: Handle) -> Option<(FileTime, FileTime)> {
    let (mut c, mut e, mut k, mut u) = Default::default();
    (GetProcessTimes(process, &mut c, &mut e, &mut k, &mut u) != 0).then_some((k, u))
}

/// Trims large processes that used no CPU for 5 seconds.
/// Skips this process and everything sharing the foreground app's exe name.
fn trim_ram() {
    let Some(list) = processes() else { return };
    let mut front = 0;
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut front) };
    let front_name = list.iter().find(|(pid, _)| *pid == front).map(|(_, n)| n.clone());

    let mut candidates = Vec::new();
    for (pid, name) in &list {
        if *pid == process::id() || Some(name) == front_name.as_ref() {
            continue;
        }
        unsafe {
            let p = OpenProcess(PROCESS_QUERY_LIMITED | PROCESS_SET_QUOTA, 0, *pid);
            if p.is_null() {
                continue; // system or elevated process: not ours to touch
            }
            let mut mem: MemoryCounters = std::mem::zeroed();
            let size = std::mem::size_of::<MemoryCounters>() as u32;
            let big = K32GetProcessMemoryInfo(p, &mut mem, size) != 0
                && mem.WorkingSetSize >= TRIM_MIN_BYTES;
            match cpu_time(p) {
                Some(time) if big => candidates.push((p, time)),
                _ => {
                    CloseHandle(p);
                }
            }
        }
    }
    thread::sleep(Duration::from_secs(5));
    for (p, before) in candidates {
        unsafe {
            if cpu_time(p) == Some(before) {
                K32EmptyWorkingSet(p);
            }
            CloseHandle(p);
        }
    }
}

// ---- Install / uninstall ----
fn installed_path() -> Option<PathBuf> {
    let appdata = PathBuf::from(env::var_os("APPDATA")?);
    Some(appdata.join(r"Microsoft\Windows\Start Menu\Programs\Startup").join(INSTALLED_NAME))
}

fn stop_running_copy() {
    let target = INSTALLED_NAME.to_lowercase();
    for (pid, name) in processes().unwrap_or_default() {
        if name != target || pid == process::id() {
            continue;
        }
        unsafe {
            let p = OpenProcess(PROCESS_TERMINATE | SYNCHRONIZE, 0, pid);
            if !p.is_null() {
                TerminateProcess(p, 0);
                WaitForSingleObject(p, 5000);
                CloseHandle(p);
            }
        }
    }
}

fn run_daemon() {
    unsafe {
        let name = wide(r"Local\LiteCleanerSingleInstance");
        let mutex = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
        if mutex.is_null() || GetLastError() == ALREADY_EXISTS {
            return;
        }
        // Low CPU, disk and memory priority.
        SetPriorityClass(GetCurrentProcess(), BACKGROUND_MODE);
    }
    loop {
        clean_all();
        if TRIM_RAM && memory_load() > RAM_LIMIT_PERCENT {
            trim_ram();
        }
        thread::sleep(INTERVAL);
    }
}

fn main() {
    let (Ok(me), Some(target)) = (env::current_exe(), installed_path()) else { return };
    let same = me.to_string_lossy().to_lowercase() == target.to_string_lossy().to_lowercase();

    if env::args().any(|a| a.eq_ignore_ascii_case("/uninstall")) {
        stop_running_copy();
        match fs::remove_file(&target) {
            Ok(()) => message("Uninstalled."),
            Err(e) => message(&format!(
                "Could not remove {}\n{e}\n\nRun /uninstall from the original setup.exe.",
                target.display()
            )),
        }
    } else if same {
        run_daemon();
    } else {
        stop_running_copy(); // allows upgrading in place
        let result = fs::copy(&me, &target).and_then(|_| process::Command::new(&target).spawn());
        match result {
            Ok(_) => message("Installed. It is running now and will start with Windows."),
            Err(e) => message(&format!("Installation failed: {e}")),
        }
    }
}
