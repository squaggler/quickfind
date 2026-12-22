//! Keeps the index up to date: loads the saved copy, runs one catch-up scan,
//! then lets Windows report changes so the disk is not scanned over and over.

use crate::index::{fixed_drives, Index, Pace};
use std::collections::HashSet;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::Threading::*;

pub static INDEX: LazyLock<RwLock<Index>> = LazyLock::new(Default::default);
pub static SCANNING: AtomicBool = AtomicBool::new(true);
pub static FOUND: AtomicUsize = AtomicUsize::new(0);
/// Whether the window is on screen. Updates are less frequent when it is not.
pub static VISIBLE: AtomicBool = AtomicBool::new(false);

static CHANGED: LazyLock<Mutex<HashSet<Vec<u8>>>> = LazyLock::new(Default::default);
static MISSED: AtomicBool = AtomicBool::new(false);
static SCANNED: Mutex<Option<Index>> = Mutex::new(None);

const HIDDEN_INTERVAL: Duration = Duration::from_secs(15);
const RESCAN_INTERVAL: Duration = Duration::from_secs(600);

fn cache_path() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map_or_else(std::env::temp_dir, PathBuf::from);
    base.join("QuickFind").join("index.bin")
}

pub fn save() {
    let index = INDEX.read().unwrap();
    if index.count() > 0 {
        let _ = index.save(&cache_path());
    }
}

/// Hands memory that is not in use back to Windows.
pub fn trim_memory() {
    unsafe { SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX) };
}

fn start_scan(pace: Pace) {
    SCANNING.store(true, Ordering::SeqCst);
    FOUND.store(0, Ordering::Relaxed);
    thread::spawn(move || {
        let owed = Mutex::new(Duration::ZERO);
        let index = Index::scan(fixed_drives(), &FOUND, pace, |worked| {
            // Hidden: work a tenth of the time on one core, about 1% of the CPU.
            if pace == Pace::Background && !VISIBLE.load(Ordering::SeqCst) {
                let mut owed = owed.lock().unwrap();
                *owed += worked * 9;
                if *owed > Duration::from_millis(100) {
                    thread::sleep(std::mem::take(&mut *owed).min(Duration::from_secs(1)));
                }
            }
        });
        *SCANNED.lock().unwrap() = Some(index);
    });
}

/// Runs for as long as the app does. `notify` is called when the index changes.
pub fn run(notify: impl Fn()) {
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST) };
    for drive in fixed_drives() {
        thread::spawn(move || watch(&drive));
    }
    let pace = match Index::load(&cache_path()) {
        Some(index) => {
            *INDEX.write().unwrap() = index;
            notify();
            if VISIBLE.load(Ordering::SeqCst) { Pace::Gentle } else { Pace::Background }
        }
        None => Pace::Normal,
    };
    start_scan(pace);

    // Changes seen during a scan are applied again to the scan's result.
    let mut during_scan: HashSet<Vec<u8>> = HashSet::new();
    let (mut last_update, mut last_scan) = (Instant::now(), Instant::now());
    loop {
        thread::sleep(Duration::from_secs(1));
        let visible = VISIBLE.load(Ordering::SeqCst);
        let done = SCANNED.lock().unwrap().take();
        if let Some(index) = done {
            let _ = index.save(&cache_path());
            *INDEX.write().unwrap() = index;
            CHANGED.lock().unwrap().extend(during_scan.drain());
            last_scan = Instant::now();
            SCANNING.store(false, Ordering::SeqCst);
            notify();
            if !visible {
                trim_memory();
            }
        }
        let scanning = SCANNING.load(Ordering::SeqCst);
        let ready = INDEX.read().unwrap().count() > 0;
        if ready && (visible || last_update.elapsed() >= HIDDEN_INTERVAL) {
            last_update = Instant::now();
            let changed = std::mem::take(&mut *CHANGED.lock().unwrap());
            if !changed.is_empty() {
                let update = Index::prepare(&INDEX, &changed);
                INDEX.write().unwrap().apply(update);
                if scanning {
                    during_scan.extend(changed);
                }
                notify();
            }
        }
        if !scanning && last_scan.elapsed() > RESCAN_INTERVAL && MISSED.swap(false, Ordering::SeqCst) {
            start_scan(Pace::Background);
        }
    }
}

/// Collects the folders on one drive in which something changed.
fn watch(drive: &str) {
    let path: Vec<u16> = drive.encode_utf16().chain([0]).collect();
    // u32 items because Windows needs the buffer aligned to 4 bytes.
    let mut buf = vec![0u32; 64 * 1024];
    unsafe {
        let h = CreateFileW(
            path.as_ptr(),
            FILE_LIST_DIRECTORY,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            null_mut(),
        );
        if h == INVALID_HANDLE_VALUE {
            return;
        }
        let what = FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME | FILE_NOTIFY_CHANGE_LAST_WRITE;
        loop {
            let mut size = 0;
            let ok = ReadDirectoryChangesW(h, buf.as_mut_ptr() as *mut _, (buf.len() * 4) as u32, 1, what, &mut size, null_mut(), None);
            if ok == 0 || size == 0 {
                // Too many changes at once for Windows to list: scan again later.
                MISSED.store(true, Ordering::SeqCst);
                thread::sleep(Duration::from_secs(1));
                continue;
            }
            let base = buf.as_ptr() as *const u8;
            let mut at = 0;
            let mut changed = CHANGED.lock().unwrap();
            loop {
                let e = base.add(at) as *const FILE_NOTIFY_INFORMATION;
                let name = std::slice::from_raw_parts((*e).FileName.as_ptr(), (*e).FileNameLength as usize / 2);
                let slash = name.iter().rposition(|&c| c == b'\\' as u16).unwrap_or(0);
                changed.insert(format!("{drive}{}", String::from_utf16_lossy(&name[..slash])).into_bytes());
                if (*e).NextEntryOffset == 0 {
                    break;
                }
                at += (*e).NextEntryOffset as usize;
            }
        }
    }
}
