#![windows_subsystem = "windows"]

mod engine;
mod index;

use engine::{FOUND, INDEX, SCANNING, VISIBLE};
use index::{Column, Index, Sort};
use std::cell::RefCell;
use std::ptr::{null, null_mut};
use std::sync::atomic::Ordering;
use std::thread;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Globalization::{GetDateFormatEx, GetTimeFormatEx, DATE_SHORTDATE, TIME_NOSECONDS};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::ApplicationInstallationAndServicing::*;
use windows_sys::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};
use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const ID_SEARCH: usize = 100;
const ID_LIST: usize = 101;
const ID_OPEN: usize = 102;
const ID_FOLDER: usize = 103;
const WM_INDEX_CHANGED: u32 = WM_APP + 1;
const WM_SHOW_APP: u32 = WM_APP + 2;
const WM_TRAY: u32 = WM_APP + 3;
const WM_QUIT_APP: u32 = WM_APP + 4;
const CLASS: &str = "QuickFindWindow";
const ICON: &[u8] = include_bytes!("../icon.png");
const TIMER_PROGRESS: usize = 1;
const MAX_SHOWN: usize = 1000;
const SS_NOPREFIX: u32 = 0x80;
const SS_CENTERIMAGE: u32 = 0x200;
const ACTCTX_FLAG_ASSEMBLY_DIRECTORY_VALID: u32 = 0x4;
const ACTCTX_FLAG_RESOURCE_NAME_VALID: u32 = 0x8;

/// Column, title, width (0 = stretch), first click sorts high to low.
const COLUMNS: [(Column, &str, i32, bool); 6] = [
    (Column::Name, "Name", 0, false),
    (Column::Folder, "Folder", 0, false),
    (Column::Type, "Type", 90, false),
    (Column::Size, "Size", 85, true),
    (Column::Modified, "Modified", 130, true),
    (Column::Created, "Created", 130, true),
];

#[derive(Default)]
struct App {
    search: HWND,
    list: HWND,
    open: HWND,
    folder: HWND,
    status: HWND,
    font: HFONT,
    taskbar_created: u32,
    rows: Vec<Row>,
    total: usize,
    sort: Sort,
    text: Vec<u16>,
}

thread_local!(static APP: RefCell<App> = RefCell::new(App::default()));

/// Reads from the app state. The borrow ends before any window call is made,
/// because window calls can re-enter the window procedure.
fn app<T>(f: impl FnOnce(&mut App) -> T) -> T {
    APP.with(|a| f(&mut a.borrow_mut()))
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn thousands(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn size_text(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut n = bytes as f64;
    let mut unit = "";
    for u in ["KB", "MB", "GB", "TB"] {
        n /= 1024.0;
        unit = u;
        if n < 1000.0 {
            break;
        }
    }
    if n < 10.0 { format!("{n:.1} {unit}") } else { format!("{n:.0} {unit}") }
}

/// Local date and time in the user's own Windows format.
fn date_text(secs: u32) -> String {
    if secs == 0 {
        return String::new();
    }
    let ticks = (secs as u64 + 11_644_473_600) * 10_000_000;
    let ft = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    let (mut d, mut t) = ([0u16; 64], [0u16; 64]);
    let (nd, nt) = unsafe {
        let mut utc: SYSTEMTIME = std::mem::zeroed();
        let mut local: SYSTEMTIME = std::mem::zeroed();
        FileTimeToSystemTime(&ft, &mut utc);
        SystemTimeToTzSpecificLocalTime(null(), &utc, &mut local);
        (
            GetDateFormatEx(null(), DATE_SHORTDATE, &local, null(), d.as_mut_ptr(), 64, null()),
            GetTimeFormatEx(null(), TIME_NOSECONDS, &local, null(), t.as_mut_ptr(), 64),
        )
    };
    let text = |b: &[u16], n: i32| String::from_utf16_lossy(&b[..(n - 1).max(0) as usize]);
    format!("{} {}", text(&d, nd), text(&t, nt))
}

/// One result, copied out so the index can change while it is on screen.
#[derive(PartialEq)]
struct Row {
    name: String,
    folder: String,
    kind: String,
    size: u64,
    modified: u32,
    created: u32,
}

impl Row {
    fn new(index: &Index, i: u32) -> Row {
        let kind = if index.is_folder(i) {
            "Folder".into()
        } else {
            match index.extension(i as usize) {
                b"" => "File".into(),
                e => String::from_utf8_lossy(e).to_uppercase(),
            }
        };
        Row {
            name: index.name(i),
            folder: index.dir(i),
            kind,
            size: index.size(i),
            modified: index.modified(i),
            created: index.created(i),
        }
    }

    fn path(&self) -> String {
        let sep = if self.folder.ends_with('\\') { "" } else { "\\" };
        format!("{}{sep}{}", self.folder, self.name)
    }

    fn cell(&self, column: Column) -> String {
        match column {
            Column::Name => self.name.clone(),
            Column::Folder => self.folder.clone(),
            Column::Type => self.kind.clone(),
            Column::Size => size_text(self.size),
            Column::Modified => date_text(self.modified),
            Column::Created => date_text(self.created),
        }
    }
}

// ---- search and actions ----

unsafe fn window_text(h: HWND) -> String {
    let mut buf = vec![0u16; GetWindowTextLengthW(h) as usize + 1];
    let n = GetWindowTextW(h, buf.as_mut_ptr(), buf.len() as i32);
    String::from_utf16_lossy(&buf[..n as usize])
}

unsafe fn selected_row(list: HWND) -> Option<usize> {
    let i = SendMessageW(list, LVM_GETNEXTITEM, usize::MAX, LVNI_SELECTED as isize);
    (i >= 0).then_some(i as usize)
}

unsafe fn selected_path() -> Option<String> {
    let row = selected_row(app(|a| a.list))?;
    app(|a| a.rows.get(row).map(Row::path))
}

unsafe fn select_row(list: HWND, row: usize) {
    let mut it: LVITEMW = std::mem::zeroed();
    it.stateMask = LVIS_SELECTED | LVIS_FOCUSED;
    SendMessageW(list, LVM_SETITEMSTATE, usize::MAX, &it as *const _ as isize);
    it.state = LVIS_SELECTED | LVIS_FOCUSED;
    SendMessageW(list, LVM_SETITEMSTATE, row, &it as *const _ as isize);
    SendMessageW(list, LVM_ENSUREVISIBLE, row, 0);
}

/// Runs the search again and shows the results from the top.
unsafe fn run_search() {
    let list = app(|a| a.list);
    let rows = find();
    let count = rows.len();
    app(|a| a.rows = rows);
    SendMessageW(list, LVM_SETITEMCOUNT, count, 0);
    if count > 0 {
        select_row(list, 0);
    }
    InvalidateRect(list, null(), 1);
    update_status();
}

unsafe fn find() -> Vec<Row> {
    let (search, sort) = app(|a| (a.search, a.sort));
    let query = window_text(search);
    let index = INDEX.read().unwrap();
    let r = index.search(&query, sort, MAX_SHOWN);
    app(|a| a.total = r.total);
    r.items.iter().map(|&i| Row::new(&index, i)).collect()
}

/// The files on disk changed: updates the list without moving it or the
/// selection under the user's hands.
unsafe fn refresh() {
    let list = app(|a| a.list);
    let rows = find();
    if app(|a| a.rows == rows) {
        update_status();
        return;
    }
    let selected = selected_path();
    let was_empty = app(|a| a.rows.is_empty());
    let row = selected.and_then(|p| rows.iter().position(|r| r.path() == p));
    let count = rows.len();
    app(|a| a.rows = rows);
    SendMessageW(list, LVM_SETITEMCOUNT, count, LVSICF_NOSCROLL as isize);
    let mut it: LVITEMW = std::mem::zeroed();
    it.stateMask = LVIS_SELECTED | LVIS_FOCUSED;
    SendMessageW(list, LVM_SETITEMSTATE, usize::MAX, &it as *const _ as isize);
    if let Some(row) = row.or((was_empty && count > 0).then_some(0)) {
        it.state = LVIS_SELECTED | LVIS_FOCUSED;
        SendMessageW(list, LVM_SETITEMSTATE, row, &it as *const _ as isize);
    }
    InvalidateRect(list, null(), 1);
    update_status();
}

/// First click sorts, second reverses, third goes back to best match.
unsafe fn sort_by(col: usize) {
    let (column, _, _, high_first) = COLUMNS[col];
    let (list, sort) = app(|a| {
        a.sort = match a.sort {
            Some((c, desc)) if c == column => (desc == high_first).then_some((c, !desc)),
            _ => Some((column, high_first)),
        };
        (a.list, a.sort)
    });
    let header = SendMessageW(list, LVM_GETHEADER, 0, 0) as HWND;
    for (i, c) in COLUMNS.iter().enumerate() {
        let mut h: HDITEMW = std::mem::zeroed();
        h.mask = HDI_FORMAT;
        SendMessageW(header, HDM_GETITEMW, i, &mut h as *mut _ as isize);
        h.fmt &= !(HDF_SORTUP | HDF_SORTDOWN);
        match sort {
            Some((s, true)) if s == c.0 => h.fmt |= HDF_SORTDOWN,
            Some((s, false)) if s == c.0 => h.fmt |= HDF_SORTUP,
            _ => {}
        }
        SendMessageW(header, HDM_SETITEMW, i, &h as *const _ as isize);
    }
    run_search();
}

unsafe fn update_status() {
    let (search, list, status, open, folder) = app(|a| (a.search, a.list, a.status, a.open, a.folder));
    let typed = !window_text(search).trim().is_empty();
    let scanning = SCANNING.load(Ordering::SeqCst);
    let count = INDEX.read().unwrap().count();
    let msg = app(|a| {
        if count == 0 {
            if scanning {
                format!("First-time setup: {} items found so far...", thousands(FOUND.load(Ordering::Relaxed)))
            } else {
                "Nothing found on this PC".into()
            }
        } else if !typed {
            format!("{} files and folders ready to search", thousands(count))
        } else if a.total > a.rows.len() {
            format!("Best {} of {} matches", thousands(a.rows.len()), thousands(a.total))
        } else {
            format!("{} {}", thousands(a.total), if a.total == 1 { "match" } else { "matches" })
        }
    });
    if window_text(status) != msg {
        SetWindowTextW(status, wide(&msg).as_ptr());
    }
    let on = selected_row(list).is_some() as i32;
    for b in [open, folder] {
        if IsWindowEnabled(b) != on {
            EnableWindow(b, on);
        }
    }
}

unsafe fn warn(hwnd: HWND, msg: &str) {
    MessageBoxW(hwnd, wide(msg).as_ptr(), wide("QuickFind").as_ptr(), MB_OK | MB_ICONINFORMATION);
}

unsafe fn open_selected(hwnd: HWND, folder: bool) {
    let Some(path) = selected_path() else { return };
    if std::fs::symlink_metadata(format!("\\\\?\\{path}")).is_err() {
        warn(hwnd, &format!("This item has been moved or deleted:\n\n{path}"));
        return;
    }
    let ok = if folder {
        let pidl = ILCreateFromPathW(wide(&path).as_ptr());
        let ok = !pidl.is_null() && SHOpenFolderAndSelectItems(pidl, 0, null(), 0) >= 0;
        ILFree(pidl);
        ok
    } else {
        let parent = path.rsplit_once('\\').map_or("", |p| p.0);
        let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
        let (file, dir) = (wide(&path), wide(&format!("{parent}\\")));
        info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        info.hwnd = hwnd;
        info.lpFile = file.as_ptr();
        info.lpDirectory = dir.as_ptr();
        info.nShow = SW_SHOWNORMAL;
        // Windows shows its own message on failure, including "How do you want to open this?"
        ShellExecuteExW(&mut info);
        true
    };
    if !ok {
        warn(hwnd, &format!("Windows could not open this folder:\n\n{path}"));
    }
}

// ---- running in the background ----

unsafe fn load_icon() -> HICON {
    CreateIconFromResourceEx(ICON.as_ptr(), ICON.len() as u32, 1, 0x0003_0000, 0, 0, LR_DEFAULTSIZE)
}

unsafe fn tray_icon(hwnd: HWND, action: u32) {
    let mut n: NOTIFYICONDATAW = std::mem::zeroed();
    n.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    n.hWnd = hwnd;
    n.uID = 1;
    n.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    n.uCallbackMessage = WM_TRAY;
    n.hIcon = load_icon();
    let tip = wide("QuickFind");
    n.szTip[..tip.len()].copy_from_slice(&tip);
    Shell_NotifyIconW(action, &n);
    DestroyIcon(n.hIcon);
}

unsafe fn tray_menu(hwnd: HWND) {
    let menu = CreatePopupMenu();
    AppendMenuW(menu, MF_STRING, 1, wide("Open QuickFind").as_ptr());
    AppendMenuW(menu, MF_STRING, 2, wide("Quit").as_ptr());
    let mut p: POINT = std::mem::zeroed();
    GetCursorPos(&mut p);
    // Without this the menu stays open when the user clicks elsewhere.
    SetForegroundWindow(hwnd);
    let choice = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, p.x, p.y, 0, hwnd, null());
    DestroyMenu(menu);
    match choice {
        1 => show(hwnd),
        2 => {
            ShowWindow(hwnd, SW_HIDE);
            engine::save();
            DestroyWindow(hwnd);
        }
        _ => {}
    }
}

unsafe fn show(hwnd: HWND) {
    VISIBLE.store(true, Ordering::SeqCst);
    ShowWindow(hwnd, if IsIconic(hwnd) != 0 { SW_RESTORE } else { SW_SHOW });
    SetForegroundWindow(hwnd);
    let search = app(|a| a.search);
    SetFocus(search);
    SendMessageW(search, EM_SETSEL, 0, -1);
    refresh();
}

/// Passes the request to a QuickFind that is already running, if there is one.
unsafe fn use_running_app(background: bool, quit: bool) -> bool {
    let other = FindWindowW(wide(CLASS).as_ptr(), null());
    if other.is_null() {
        return quit;
    }
    let mut pid = 0;
    GetWindowThreadProcessId(other, &mut pid);
    if quit {
        let process = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        PostMessageW(other, WM_QUIT_APP, 0, 0);
        WaitForSingleObject(process, 5000);
    } else if !background {
        AllowSetForegroundWindow(pid);
        PostMessageW(other, WM_SHOW_APP, 0, 0);
    }
    true
}

// ---- window ----

unsafe fn child(parent: HWND, class: &str, text: &str, style: u32, ex: u32, id: usize) -> HWND {
    CreateWindowExW(
        ex,
        wide(class).as_ptr(),
        wide(text).as_ptr(),
        WS_CHILD | WS_VISIBLE | style,
        0, 0, 0, 0,
        parent,
        id as HMENU,
        GetModuleHandleW(null()),
        null(),
    )
}

unsafe fn create_controls(hwnd: HWND) {
    let search = child(hwnd, "EDIT", "", WS_TABSTOP | WS_BORDER | ES_AUTOHSCROLL as u32, 0, ID_SEARCH);
    let list = child(
        hwnd,
        "SysListView32",
        "",
        WS_TABSTOP | WS_BORDER | LVS_REPORT | LVS_OWNERDATA | LVS_SINGLESEL | LVS_SHOWSELALWAYS,
        0,
        ID_LIST,
    );
    let open = child(hwnd, "BUTTON", "Open", WS_TABSTOP | WS_DISABLED, 0, ID_OPEN);
    let folder = child(hwnd, "BUTTON", "Show in folder", WS_TABSTOP | WS_DISABLED, 0, ID_FOLDER);
    let status = child(hwnd, "STATIC", "Loading...", SS_CENTERIMAGE | SS_NOPREFIX, 0, 0);
    app(|a| {
        a.search = search;
        a.list = list;
        a.open = open;
        a.folder = folder;
        a.status = status;
    });
    SendMessageW(search, EM_SETCUEBANNER, 1, wide("Type part of a file or folder name").as_ptr() as isize);
    SendMessageW(search, EM_SETLIMITTEXT, 256, 0);
    let ex = LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER;
    SendMessageW(list, LVM_SETEXTENDEDLISTVIEWSTYLE, ex as usize, ex as isize);
    SetWindowTheme(list, wide("Explorer").as_ptr(), null());
    for (i, col) in COLUMNS.iter().enumerate() {
        let mut title = wide(col.1);
        let mut c: LVCOLUMNW = std::mem::zeroed();
        c.mask = LVCF_TEXT | LVCF_WIDTH | LVCF_FMT;
        c.fmt = if col.0 == Column::Size { LVCFMT_RIGHT } else { LVCFMT_LEFT };
        c.cx = 100;
        c.pszText = title.as_mut_ptr();
        SendMessageW(list, LVM_INSERTCOLUMNW, i, &c as *const _ as isize);
    }
    set_font(hwnd);
    SetFocus(search);
}

unsafe fn set_font(hwnd: HWND) {
    let dpi = GetDpiForWindow(hwnd) as i32;
    let font = CreateFontW(-14 * dpi / 96, 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0, wide("Segoe UI").as_ptr());
    let (old, all) = app(|a| {
        (std::mem::replace(&mut a.font, font), [a.search, a.list, a.open, a.folder, a.status])
    });
    for h in all {
        SendMessageW(h, WM_SETFONT, font as usize, 1);
    }
    if !old.is_null() {
        DeleteObject(old);
    }
}

unsafe fn layout(hwnd: HWND) {
    let mut r: RECT = std::mem::zeroed();
    GetClientRect(hwnd, &mut r);
    let dpi = GetDpiForWindow(hwnd) as i32;
    let px = |v: i32| v * dpi / 96;
    let (gap, bw, bh, sh) = (px(10), px(120), px(32), px(28));
    let (w, h) = (r.right, r.bottom);
    let (search, list, open, folder, status) = app(|a| (a.search, a.list, a.open, a.folder, a.status));
    let inner = (w - 2 * gap).max(0);
    let row = h - gap - bh;
    MoveWindow(search, gap, gap, inner, sh, 1);
    MoveWindow(list, gap, gap * 2 + sh, inner, (row - gap * 3 - sh).max(0), 1);
    MoveWindow(folder, w - gap - bw, row, bw, bh, 1);
    MoveWindow(open, w - gap * 2 - bw * 2, row, bw, bh, 1);
    MoveWindow(status, gap, row, (w - gap * 4 - bw * 2).max(0), bh, 1);
    let usable = inner - GetSystemMetricsForDpi(SM_CXVSCROLL, dpi as u32) - px(4);
    // Name and Folder (width 0) share what the fixed columns leave over.
    let free = (usable - px(COLUMNS.iter().map(|c| c.2).sum::<i32>())).max(px(200));
    for (i, c) in COLUMNS.iter().enumerate() {
        let width = if c.2 == 0 { free / 2 } else { px(c.2) };
        SendMessageW(list, LVM_SETCOLUMNWIDTH, i, width as isize);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_CREATE => {
            create_controls(hwnd);
            tray_icon(hwnd, NIM_ADD);
            SetTimer(hwnd, TIMER_PROGRESS, 200, None);
            let hwnd = hwnd as isize;
            thread::spawn(move || {
                engine::run(|| {
                    PostMessageW(hwnd as HWND, WM_INDEX_CHANGED, 0, 0);
                })
            });
        }
        WM_SIZE => layout(hwnd),
        WM_DPICHANGED => {
            let r = &*(lp as *const RECT);
            set_font(hwnd);
            SetWindowPos(hwnd, null_mut(), r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
        }
        WM_GETMINMAXINFO => {
            let dpi = GetDpiForWindow(hwnd).max(96) as i32;
            (*(lp as *mut MINMAXINFO)).ptMinTrackSize = POINT { x: 780 * dpi / 96, y: 300 * dpi / 96 };
        }
        WM_SETFOCUS => {
            SetFocus(app(|a| a.search));
        }
        WM_TIMER => {
            if INDEX.read().unwrap().count() > 0 || !SCANNING.load(Ordering::SeqCst) {
                KillTimer(hwnd, TIMER_PROGRESS);
            }
            update_status();
        }
        WM_INDEX_CHANGED => {
            if VISIBLE.load(Ordering::SeqCst) {
                refresh();
            }
        }
        WM_SHOW_APP => show(hwnd),
        WM_CLOSE => {
            VISIBLE.store(false, Ordering::SeqCst);
            ShowWindow(hwnd, SW_HIDE);
            engine::trim_memory();
        }
        WM_TRAY => match lp as u32 {
            WM_LBUTTONUP => show(hwnd),
            WM_RBUTTONUP => tray_menu(hwnd),
            _ => {}
        },
        WM_QUIT_APP => {
            DestroyWindow(hwnd);
        }
        WM_ENDSESSION => {
            if wp != 0 {
                engine::save();
                DestroyWindow(hwnd);
            }
        }
        WM_COMMAND => match (wp & 0xffff, (wp >> 16) as u32) {
            (ID_SEARCH, EN_CHANGE) => run_search(),
            (ID_OPEN, BN_CLICKED) => open_selected(hwnd, false),
            (ID_FOLDER, BN_CLICKED) => open_selected(hwnd, true),
            _ => {}
        },
        WM_NOTIFY => {
            let n = &*(lp as *const NMHDR);
            if n.idFrom == ID_LIST {
                match n.code {
                    LVN_GETDISPINFOW => {
                        let item = &mut (*(lp as *mut NMLVDISPINFOW)).item;
                        if item.mask & LVIF_TEXT != 0 {
                            app(|a| {
                                let s = match a.rows.get(item.iItem as usize) {
                                    Some(r) => r.cell(COLUMNS[item.iSubItem as usize].0),
                                    None => String::new(),
                                };
                                a.text = wide(&s);
                                item.pszText = a.text.as_mut_ptr();
                            });
                        }
                    }
                    LVN_COLUMNCLICK => sort_by((*(lp as *const NMLISTVIEW)).iSubItem as usize),
                    LVN_ITEMCHANGED => update_status(),
                    NM_DBLCLK => open_selected(hwnd, false),
                    _ => {}
                }
            }
        }
        WM_CTLCOLORSTATIC => {
            SetBkMode(wp as HDC, TRANSPARENT as i32);
            return GetSysColorBrush(COLOR_WINDOW) as LRESULT;
        }
        WM_DESTROY => {
            tray_icon(hwnd, NIM_DELETE);
            PostQuitMessage(0);
        }
        // Explorer restarted, so the icon has to be added again.
        _ if msg == app(|a| a.taskbar_created) => tray_icon(hwnd, NIM_ADD),
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    0
}

/// Keyboard: Enter opens the item, Ctrl+Enter shows it in its folder, Up/Down move the
/// selection while typing. Returns true if the key was handled.
unsafe fn handle_key(hwnd: HWND, m: &MSG) -> bool {
    if m.message != WM_KEYDOWN {
        return false;
    }
    let (search, list) = app(|a| (a.search, a.list));
    let focus = m.hwnd;
    match m.wParam as u16 {
        VK_RETURN if focus == search || focus == list => {
            open_selected(hwnd, GetKeyState(VK_CONTROL as i32) < 0);
            true
        }
        VK_DOWN | VK_UP | VK_NEXT | VK_PRIOR if focus == search => {
            SendMessageW(list, WM_KEYDOWN, m.wParam, m.lParam);
            true
        }
        _ => false,
    }
}

/// Turns on modern control styling without needing a separate manifest file.
unsafe fn enable_visual_styles() {
    let mut dir = [0u16; 260];
    GetSystemDirectoryW(dir.as_mut_ptr(), 260);
    let src = wide("shell32.dll");
    let mut c: ACTCTXW = std::mem::zeroed();
    c.cbSize = std::mem::size_of::<ACTCTXW>() as u32;
    c.dwFlags = ACTCTX_FLAG_RESOURCE_NAME_VALID | ACTCTX_FLAG_ASSEMBLY_DIRECTORY_VALID;
    c.lpSource = src.as_ptr();
    c.lpAssemblyDirectory = dir.as_ptr();
    c.lpResourceName = 124 as _;
    let h = CreateActCtxW(&c);
    let mut cookie = 0;
    if h != INVALID_HANDLE_VALUE {
        ActivateActCtx(h, &mut cookie);
    }
}

/// `--background` starts hidden. `--quit` closes a running copy (used by the installer).
fn main() {
    let has = |flag: &str| std::env::args().any(|a| a == flag);
    let background = has("--background");
    unsafe {
        if use_running_app(background, has("--quit")) {
            return;
        }
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        enable_visual_styles();
        CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
        let icc = INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_LISTVIEW_CLASSES | ICC_STANDARD_CLASSES,
        };
        InitCommonControlsEx(&icc);

        let inst = GetModuleHandleW(null());
        let class = wide(CLASS);
        let mut wc: WNDCLASSW = std::mem::zeroed();
        wc.lpfnWndProc = Some(wndproc);
        wc.hInstance = inst;
        wc.lpszClassName = class.as_ptr();
        wc.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
        wc.hIcon = load_icon();
        wc.hbrBackground = GetSysColorBrush(COLOR_WINDOW);
        RegisterClassW(&wc);

        let dpi = GetDpiForSystem() as i32;
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            wide("QuickFind").as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            CW_USEDEFAULT, CW_USEDEFAULT,
            1120 * dpi / 96, 560 * dpi / 96,
            null_mut(), null_mut(), inst, null(),
        );
        if hwnd.is_null() {
            return;
        }
        app(|a| a.taskbar_created = RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()));
        if !background {
            show(hwnd);
        }

        let mut m: MSG = std::mem::zeroed();
        while GetMessageW(&mut m, null_mut(), 0, 0) > 0 {
            if handle_key(hwnd, &m) || IsDialogMessageW(hwnd, &m) != 0 {
                continue;
            }
            TranslateMessage(&m);
            DispatchMessageW(&m);
        }
    }
}
