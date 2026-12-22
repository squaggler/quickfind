//! File index: disk scan, live updates, on-disk cache, and in-memory search.

use memchr::memmem;
use std::cmp::Ordering as Order;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{FILETIME, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN, THREAD_PRIORITY_LOWEST};

/// All names live in one buffer, separated by a zero byte, so a search is a
/// single linear pass over memory. `lower` has the same offsets as `names`.
#[derive(Default)]
pub struct Index {
    names: Vec<u8>,
    lower: Vec<u8>,
    name_start: Vec<u32>,
    /// Folder that holds each item.
    parent: Vec<u32>,
    /// The item's own folder number, or NOT_FOLDER for files.
    folder_id: Vec<u32>,
    /// Bytes. For folders: everything inside, added up.
    size: Vec<u64>,
    /// Seconds since 1970, or 0 if unknown.
    modified: Vec<u32>,
    created: Vec<u32>,
    /// False once an item is deleted. Cleared out later by `compacted`.
    alive: Vec<bool>,
    live: usize,
    /// Full folder paths. A folder's number is always higher than its parent's.
    dirs: Vec<u8>,
    dir_start: Vec<u32>,
    dir_parent: Vec<u32>,
    dir_alive: Vec<bool>,
}

const NOT_FOLDER: u32 = u32::MAX;

#[derive(Clone, Copy, PartialEq)]
pub enum Column {
    Name,
    Folder,
    Type,
    Size,
    Modified,
    Created,
}

/// None means best match first.
pub type Sort = Option<(Column, bool)>;

/// What one scan thread collects. Folder numbers are shared by all threads.
#[derive(Default)]
struct Part {
    items: Index,
    /// Number, parent number, path (empty for links, which are not entered).
    dirs: Vec<(u32, u32, String)>,
}

/// One line of a folder listing.
pub struct Item {
    name: String,
    folder: bool,
    link: bool,
    size: u64,
    modified: u32,
    created: u32,
}

/// How hard a scan may work the PC.
#[derive(Clone, Copy, PartialEq)]
pub enum Pace {
    /// Someone is waiting for it.
    Normal,
    /// The window is open but already usable.
    Gentle,
    /// Nobody is looking: one thread at Windows' background priority.
    Background,
}

/// Fresh listings of changed folders, read before the index is locked.
pub struct Update {
    dirs: Vec<(u32, Vec<Item>)>,
    old: HashMap<u32, HashMap<String, u32>>,
    trees: Vec<(String, Vec<Item>)>,
}

pub struct Results {
    pub total: usize,
    pub items: Vec<u32>,
}

/// Lowercase without changing the byte length, so offsets stay aligned.
fn push_lower(out: &mut Vec<u8>, s: &str) {
    if s.is_ascii() {
        out.extend(s.bytes().map(|b| b.to_ascii_lowercase()));
        return;
    }
    let mut buf = [0u8; 4];
    for c in s.chars() {
        let mut low = c.to_lowercase();
        let l = match (low.next(), low.next()) {
            (Some(l), None) if l.len_utf8() == c.len_utf8() => l,
            _ => c,
        };
        out.extend_from_slice(l.encode_utf8(&mut buf).as_bytes());
    }
}

/// The zero-terminated entry starting at `starts[i]`, without its terminator.
fn entry(blob: &[u8], starts: &[u32], i: usize) -> std::ops::Range<usize> {
    let end = starts.get(i + 1).map_or(blob.len(), |&e| e as usize);
    starts[i] as usize..end - 1
}

impl Index {
    fn len(&self) -> usize {
        self.name_start.len()
    }

    /// Number of files and folders that exist.
    pub fn count(&self) -> usize {
        self.live
    }

    pub fn name(&self, i: u32) -> String {
        let r = entry(&self.names, &self.name_start, i as usize);
        String::from_utf8_lossy(&self.names[r]).into_owned()
    }

    pub fn dir(&self, i: u32) -> String {
        let r = entry(&self.dirs, &self.dir_start, self.parent[i as usize] as usize);
        String::from_utf8_lossy(&self.dirs[r]).into_owned()
    }

    pub fn is_folder(&self, i: u32) -> bool {
        self.folder_id[i as usize] != NOT_FOLDER
    }

    pub fn size(&self, i: u32) -> u64 {
        self.size[i as usize]
    }

    pub fn modified(&self, i: u32) -> u32 {
        self.modified[i as usize]
    }

    pub fn created(&self, i: u32) -> u32 {
        self.created[i as usize]
    }

    /// Lowercase extension without the dot. Empty for folders.
    pub fn extension(&self, i: usize) -> &[u8] {
        if self.folder_id[i] != NOT_FOLDER {
            return b"";
        }
        let name = &self.lower[entry(&self.lower, &self.name_start, i)];
        match memchr::memrchr(b'.', name) {
            Some(p) if p > 0 => &name[p + 1..],
            _ => b"",
        }
    }

    fn append(&mut self, o: Index) {
        let nb = self.names.len() as u32;
        self.names.extend(o.names);
        self.lower.extend(o.lower);
        self.name_start.extend(o.name_start.iter().map(|x| x + nb));
        self.parent.extend(o.parent);
        self.folder_id.extend(o.folder_id);
        self.size.extend(o.size);
        self.modified.extend(o.modified);
        self.created.extend(o.created);
        self.alive.extend(o.alive);
        self.live += o.live;
    }

    // ---- search ----

    /// Finds items whose name contains every word. Sorting covers every match,
    /// then the first `limit` are returned.
    pub fn search(&self, query: &str, sort: Sort, limit: usize) -> Results {
        let mut q = Vec::new();
        push_lower(&mut q, &query.replace('*', " "));
        let phrase = q.trim_ascii();
        let mut words: Vec<&[u8]> = phrase.split(|&b| b == b' ').filter(|w| !w.is_empty()).collect();
        if words.is_empty() || self.len() == 0 {
            return Results { total: 0, items: Vec::new() };
        }
        let first = words[0];
        words.sort_by_key(|w| std::cmp::Reverse(w.len()));

        let threads = thread::available_parallelism().map_or(4, |n| n.get());
        let step = self.len().div_ceil(threads);
        let parts: Vec<(usize, Vec<Hit>)> = thread::scope(|s| {
            let words = &words;
            let jobs: Vec<_> = (0..self.len())
                .step_by(step)
                .map(|a| {
                    let b = (a + step).min(self.len());
                    s.spawn(move || self.search_range(a, b, phrase, first, words, sort, limit))
                })
                .collect();
            jobs.into_iter().map(|j| j.join().unwrap()).collect()
        });
        let total = parts.iter().map(|p| p.0).sum();
        let mut hits: Vec<Hit> = parts.into_iter().flat_map(|p| p.1).collect();
        hits.sort_unstable_by(|x, y| self.compare(x, y, sort));
        hits.truncate(limit);
        Results { total, items: hits.into_iter().map(|h| h.1).collect() }
    }

    /// Number that decides the order; text columns use their first 8 bytes.
    fn sort_key(&self, i: usize, name: &[u8], sort: Sort, phrase: &[u8], first: &[u8]) -> u64 {
        match sort {
            None => (rank(name, phrase, first) << 32) | name.len() as u64,
            Some((Column::Name, _)) => prefix(name),
            Some((Column::Type, _)) => prefix(self.extension(i)),
            Some((Column::Folder, _)) => 0,
            Some((Column::Size, _)) => self.size[i],
            Some((Column::Modified, _)) => self.modified[i] as u64,
            Some((Column::Created, _)) => self.created[i] as u64,
        }
    }

    fn compare(&self, x: &Hit, y: &Hit, sort: Sort) -> Order {
        let (a, b) = (x.1 as usize, y.1 as usize);
        let name = |i| &self.lower[entry(&self.lower, &self.name_start, i)];
        let dir = |i: usize| {
            let d = &self.dirs[entry(&self.dirs, &self.dir_start, self.parent[i] as usize)];
            d.iter().map(|c| c.to_ascii_lowercase())
        };
        let mut o = x.0.cmp(&y.0);
        if o.is_eq() {
            o = match sort {
                Some((Column::Name, _)) => name(a).cmp(name(b)),
                Some((Column::Folder, _)) if self.parent[a] != self.parent[b] => dir(a).cmp(dir(b)),
                // Folders come before files that have no extension.
                Some((Column::Type, _)) => self
                    .extension(a)
                    .cmp(self.extension(b))
                    .then((self.folder_id[a] == NOT_FOLDER).cmp(&(self.folder_id[b] == NOT_FOLDER))),
                _ => Order::Equal,
            };
        }
        if matches!(sort, Some((_, true))) {
            o = o.reverse();
        }
        o.then(a.cmp(&b))
    }

    #[allow(clippy::too_many_arguments)]
    fn search_range(&self, a: usize, b: usize, phrase: &[u8], first: &[u8], words: &[&[u8]], sort: Sort, limit: usize) -> (usize, Vec<Hit>) {
        let end = self.name_start.get(b).map_or(self.lower.len(), |&e| e as usize);
        let main = memmem::Finder::new(words[0]);
        let rest: Vec<_> = words[1..].iter().map(memmem::Finder::new).collect();
        let (mut hits, mut total) = (Vec::new(), 0);
        let mut pos = self.name_start[a] as usize;
        let mut i = a;
        while let Some(p) = main.find(&self.lower[pos..end]) {
            let at = pos + p;
            while i + 1 < b && self.name_start[i + 1] as usize <= at {
                i += 1;
            }
            let r = entry(&self.lower, &self.name_start, i);
            pos = r.end + 1;
            let name = &self.lower[r];
            if self.alive[i] && rest.iter().all(|f| f.find(name).is_some()) {
                total += 1;
                hits.push((self.sort_key(i, name, sort, phrase, first), i as u32));
                if hits.len() >= limit * 8 {
                    hits.select_nth_unstable_by(limit, |x, y| self.compare(x, y, sort));
                    hits.truncate(limit);
                }
            }
            if pos >= end {
                break;
            }
        }
        (total, hits)
    }

    // ---- scan ----

    /// Walks every folder under `roots`. `progress` counts items found so far.
    /// `rest` is told how long each folder took, so it can slow the scan down.
    pub fn scan(roots: Vec<String>, progress: &AtomicUsize, pace: Pace, rest: impl Fn(Duration) + Sync) -> Index {
        struct Queue {
            todo: Vec<(u32, String)>,
            busy: usize,
        }
        let next_id = AtomicU32::new(roots.len() as u32);
        let todo: Vec<_> = (0..).zip(roots).collect();
        let mut dirs: Vec<_> = todo.iter().map(|(id, p)| (*id, NOT_FOLDER, p.clone())).collect();
        let queue = Mutex::new(Queue { todo, busy: 0 });
        let wake = Condvar::new();
        // More threads than this make the scan slower, not faster.
        let half = thread::available_parallelism().map_or(2, |n| n.get() / 2).max(1);
        let threads = if pace == Pace::Background { 1 } else { half };
        let parts: Vec<Part> = thread::scope(|s| {
            let jobs: Vec<_> = (0..threads)
                .map(|_| {
                    s.spawn(|| {
                        lower_priority(pace);
                        let mut part = Part::default();
                        let mut subs = Vec::new();
                        loop {
                            let (id, dir) = {
                                let mut q = queue.lock().unwrap();
                                loop {
                                    if let Some(d) = q.todo.pop() {
                                        q.busy += 1;
                                        break d;
                                    }
                                    if q.busy == 0 {
                                        return part;
                                    }
                                    q = wake.wait(q).unwrap();
                                }
                            };
                            let start = Instant::now();
                            let items = list(&dir).unwrap_or_default();
                            progress.fetch_add(items.len(), Ordering::Relaxed);
                            for item in &items {
                                let mut own = NOT_FOLDER;
                                if item.folder {
                                    own = next_id.fetch_add(1, Ordering::Relaxed);
                                    let path = if item.link { String::new() } else { join(&dir, &item.name) };
                                    if !item.link {
                                        subs.push((own, path.clone()));
                                    }
                                    part.dirs.push((own, id, path));
                                }
                                part.items.push_item(id, own, item);
                            }
                            rest(start.elapsed());
                            let mut q = queue.lock().unwrap();
                            q.busy -= 1;
                            let added = subs.len();
                            q.todo.append(&mut subs);
                            if added > 1 || q.busy == 0 {
                                wake.notify_all();
                            }
                        }
                    })
                })
                .collect();
            jobs.into_iter().map(|j| j.join().unwrap()).collect()
        });
        let mut all = Index::default();
        for p in parts {
            all.append(p.items);
            dirs.extend(p.dirs);
        }
        dirs.sort_unstable_by_key(|d| d.0);
        for (_, parent, path) in dirs {
            all.push_dir(parent, path.as_bytes());
        }
        all.add_up_folders();
        all
    }

    fn push_item(&mut self, parent: u32, folder_id: u32, item: &Item) {
        self.name_start.push(self.names.len() as u32);
        self.names.extend_from_slice(item.name.as_bytes());
        self.names.push(0);
        push_lower(&mut self.lower, &item.name);
        self.lower.push(0);
        self.parent.push(parent);
        self.folder_id.push(folder_id);
        self.size.push(item.size);
        self.modified.push(item.modified);
        self.created.push(item.created);
        self.alive.push(true);
        self.live += 1;
    }

    fn push_dir(&mut self, parent: u32, path: &[u8]) -> u32 {
        self.dir_start.push(self.dirs.len() as u32);
        self.dirs.extend_from_slice(path);
        self.dirs.push(0);
        self.dir_parent.push(parent);
        self.dir_alive.push(true);
        self.dir_start.len() as u32 - 1
    }

    // ---- live updates ----

    /// Reads the changed folders again. Only locks the index briefly.
    pub fn prepare(index: &RwLock<Index>, changed: &HashSet<Vec<u8>>) -> Update {
        let mut old: HashMap<u32, HashMap<String, u32>> = HashMap::new();
        let mut paths = Vec::new();
        {
            let ix = index.read().unwrap();
            let mut hit = vec![false; ix.dir_start.len()];
            for id in 0..hit.len() {
                let path = &ix.dirs[entry(&ix.dirs, &ix.dir_start, id)];
                if ix.dir_alive[id] && changed.contains(path) {
                    hit[id] = true;
                    old.insert(id as u32, HashMap::new());
                    paths.push((id as u32, String::from_utf8_lossy(path).into_owned()));
                }
            }
            for i in 0..ix.len() {
                if ix.alive[i] && hit[ix.parent[i] as usize] {
                    old.get_mut(&ix.parent[i]).unwrap().insert(ix.name(i as u32), i as u32);
                }
            }
        }
        let (mut dirs, mut trees) = (Vec::new(), Vec::new());
        let mut new_folders = Vec::new();
        for (id, path) in paths {
            // An unreadable folder is gone; its parent's listing removes it.
            let Some(items) = list(&path) else { continue };
            let known = &old[&id];
            let fresh = items.iter().filter(|i| i.folder && !i.link && !known.contains_key(&i.name));
            new_folders.extend(fresh.map(|i| join(&path, &i.name)));
            dirs.push((id, items));
        }
        while let Some(path) = new_folders.pop() {
            let items = list(&path).unwrap_or_default();
            let inside = items.iter().filter(|i| i.folder && !i.link);
            new_folders.extend(inside.map(|i| join(&path, &i.name)));
            trees.push((path, items));
        }
        Update { dirs, old, trees }
    }

    pub fn apply(&mut self, mut u: Update) {
        let mut new_ids = HashMap::new();
        let mut folder_removed = false;
        for (id, items) in &u.dirs {
            let mut old = u.old.remove(id).unwrap_or_default();
            for item in items {
                if let Some(&i) = old.get(&item.name) {
                    if self.is_folder(i) == item.folder {
                        old.remove(&item.name);
                        let i = i as usize;
                        self.size[i] = item.size;
                        self.modified[i] = item.modified;
                        self.created[i] = item.created;
                        continue;
                    }
                }
                self.add(*id, item, &mut new_ids);
            }
            for i in old.into_values() {
                folder_removed |= self.is_folder(i);
                self.remove(i as usize);
            }
        }
        // Parents come before the folders inside them.
        for (path, items) in &u.trees {
            if let Some(&id) = new_ids.get(path) {
                for item in items {
                    self.add(id, item, &mut new_ids);
                }
            }
        }
        if folder_removed {
            for id in 0..self.dir_parent.len() {
                let up = self.dir_parent[id];
                if up != NOT_FOLDER && !self.dir_alive[up as usize] {
                    self.dir_alive[id] = false;
                }
            }
            for i in 0..self.len() {
                if !self.dir_alive[self.parent[i] as usize] {
                    self.remove(i);
                }
            }
        }
        self.add_up_folders();
        if self.len() - self.live > self.len() / 10 {
            *self = self.compacted();
        }
    }

    fn add(&mut self, parent: u32, item: &Item, new_ids: &mut HashMap<String, u32>) {
        let mut own = NOT_FOLDER;
        if item.folder {
            let dir = String::from_utf8_lossy(&self.dirs[entry(&self.dirs, &self.dir_start, parent as usize)]);
            let path = if item.link { String::new() } else { join(&dir, &item.name) };
            own = self.push_dir(parent, path.as_bytes());
            new_ids.insert(path, own);
        }
        self.push_item(parent, own, item);
    }

    fn remove(&mut self, i: usize) {
        if self.alive[i] {
            self.alive[i] = false;
            self.live -= 1;
            if self.folder_id[i] != NOT_FOLDER {
                self.dir_alive[self.folder_id[i] as usize] = false;
            }
        }
    }

    /// A copy without the deleted items.
    fn compacted(&self) -> Index {
        let mut n = Index::default();
        let mut new_id = vec![NOT_FOLDER; self.dir_start.len()];
        let map = |ids: &[u32], id: u32| if id == NOT_FOLDER { id } else { ids[id as usize] };
        for id in 0..self.dir_start.len() {
            if self.dir_alive[id] {
                let path = &self.dirs[entry(&self.dirs, &self.dir_start, id)];
                new_id[id] = n.push_dir(map(&new_id, self.dir_parent[id]), path);
            }
        }
        for i in (0..self.len()).filter(|&i| self.alive[i]) {
            let r = entry(&self.names, &self.name_start, i);
            n.name_start.push(n.names.len() as u32);
            n.names.extend_from_slice(&self.names[r.start..=r.end]);
            n.lower.extend_from_slice(&self.lower[r.start..=r.end]);
            n.parent.push(new_id[self.parent[i] as usize]);
            n.folder_id.push(map(&new_id, self.folder_id[i]));
            n.size.push(self.size[i]);
            n.modified.push(self.modified[i]);
            n.created.push(self.created[i]);
        }
        n.live = n.len();
        n.alive = vec![true; n.len()];
        n
    }

    fn add_up_folders(&mut self) {
        let mut total = vec![0u64; self.dir_start.len()];
        for i in 0..self.len() {
            if self.alive[i] && self.folder_id[i] == NOT_FOLDER {
                total[self.parent[i] as usize] += self.size[i];
            }
        }
        for id in (0..total.len()).rev() {
            if self.dir_parent[id] != NOT_FOLDER {
                total[self.dir_parent[id] as usize] += total[id];
            }
        }
        for i in 0..self.len() {
            if self.folder_id[i] != NOT_FOLDER {
                self.size[i] = total[self.folder_id[i] as usize];
            }
        }
    }

    // ---- cache ----

    pub fn save(&self, path: &Path) -> io::Result<()> {
        if self.live < self.len() {
            return self.compacted().save(path);
        }
        if let Some(p) = path.parent() {
            fs::create_dir_all(p)?;
        }
        let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
        let mut f = fs::File::create(&tmp)?;
        f.write_all(MAGIC)?;
        for n in [self.names.len(), self.name_start.len(), self.dirs.len(), self.dir_start.len()] {
            f.write_all(&(n as u64).to_le_bytes())?;
        }
        f.write_all(&self.names)?;
        f.write_all(&self.lower)?;
        f.write_all(&self.dirs)?;
        let sizes: Vec<u8> = self.size.iter().flat_map(|x| x.to_le_bytes()).collect();
        f.write_all(&sizes)?;
        for v in [&self.name_start, &self.parent, &self.folder_id, &self.modified, &self.created, &self.dir_start, &self.dir_parent] {
            let bytes: Vec<u8> = v.iter().flat_map(|x| x.to_le_bytes()).collect();
            f.write_all(&bytes)?;
        }
        drop(f);
        fs::rename(tmp, path)
    }

    /// Returns None if the cache is missing or damaged.
    pub fn load(path: &Path) -> Option<Index> {
        let data = fs::read(path).ok()?;
        let mut rest = data.strip_prefix(MAGIC)?;
        let mut take = |n: usize| -> Option<&[u8]> {
            let (a, b) = rest.split_at_checked(n)?;
            rest = b;
            Some(a)
        };
        let mut sizes = [0usize; 4];
        for s in &mut sizes {
            *s = u64::from_le_bytes(take(8)?.try_into().ok()?) as usize;
        }
        let [names, count, dirs, dir_count] = sizes;
        let column = count.checked_mul(4)?;
        let ints = |b: &[u8]| -> Vec<u32> {
            b.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect()
        };
        let idx = Index {
            names: take(names)?.to_vec(),
            lower: take(names)?.to_vec(),
            dirs: take(dirs)?.to_vec(),
            size: take(count.checked_mul(8)?)?
                .chunks_exact(8)
                .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
                .collect(),
            name_start: ints(take(column)?),
            parent: ints(take(column)?),
            folder_id: ints(take(column)?),
            modified: ints(take(column)?),
            created: ints(take(column)?),
            dir_start: ints(take(dir_count.checked_mul(4)?)?),
            dir_parent: ints(take(dir_count.checked_mul(4)?)?),
            alive: vec![true; count],
            live: count,
            dir_alive: vec![true; dir_count],
        };
        let ordered = |s: &[u32], len: usize| {
            s.windows(2).all(|w| w[0] < w[1]) && s.last().map_or(true, |&l| (l as usize) < len)
        };
        (ordered(&idx.name_start, names)
            && ordered(&idx.dir_start, dirs)
            && idx.parent.iter().all(|&d| (d as usize) < dir_count)
            && idx.folder_id.iter().all(|&d| d == NOT_FOLDER || (d as usize) < dir_count)
            && idx.dir_parent.iter().enumerate().all(|(id, &d)| d == NOT_FOLDER || (d as usize) < id))
        .then_some(idx)
    }
}

const MAGIC: &[u8] = b"QFINDv3\0";

fn lower_priority(pace: Pace) {
    let level = match pace {
        Pace::Normal => return,
        Pace::Gentle => THREAD_PRIORITY_LOWEST,
        Pace::Background => THREAD_MODE_BACKGROUND_BEGIN,
    };
    unsafe { SetThreadPriority(GetCurrentThread(), level) };
}

fn join(dir: &str, name: &str) -> String {
    let sep = if dir.ends_with('\\') { "" } else { "\\" };
    format!("{dir}{sep}{name}")
}

/// Lists one folder. None if it cannot be read.
fn list(dir: &str) -> Option<Vec<Item>> {
    let pattern: Vec<u16> = format!("\\\\?\\{}\0", join(dir, "*")).encode_utf16().collect();
    let mut items = Vec::new();
    unsafe {
        let mut d: WIN32_FIND_DATAW = std::mem::zeroed();
        let h = FindFirstFileExW(
            pattern.as_ptr(),
            FindExInfoBasic,
            &mut d as *mut _ as *mut _,
            FindExSearchNameMatch,
            std::ptr::null(),
            FIND_FIRST_EX_LARGE_FETCH,
        );
        if h == INVALID_HANDLE_VALUE {
            return None;
        }
        loop {
            let n = d.cFileName.iter().position(|&c| c == 0).unwrap_or(d.cFileName.len());
            let name = String::from_utf16_lossy(&d.cFileName[..n]);
            if name != "." && name != ".." {
                items.push(Item {
                    name,
                    folder: d.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0,
                    // Junctions and symlinks loop. OneDrive folders are not links.
                    link: d.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
                        && d.dwReserved0 & 0x2000_0000 != 0,
                    size: ((d.nFileSizeHigh as u64) << 32) | d.nFileSizeLow as u64,
                    modified: unix_time(d.ftLastWriteTime),
                    created: unix_time(d.ftCreationTime),
                });
            }
            if FindNextFileW(h, &mut d) == 0 {
                break;
            }
        }
        FindClose(h);
    }
    Some(items)
}

/// Sort key and item number.
type Hit = (u64, u32);

fn prefix(s: &[u8]) -> u64 {
    let mut b = [0u8; 8];
    let n = s.len().min(8);
    b[..n].copy_from_slice(&s[..n]);
    u64::from_be_bytes(b)
}

fn unix_time(t: FILETIME) -> u32 {
    let ticks = ((t.dwHighDateTime as u64) << 32) | t.dwLowDateTime as u64;
    (ticks / 10_000_000).saturating_sub(11_644_473_600).min(u32::MAX as u64) as u32
}

/// Lower is better: exact name, starts with, starts a word, anywhere.
fn rank(name: &[u8], phrase: &[u8], first: &[u8]) -> u64 {
    if name.starts_with(phrase) && matches!(name.get(phrase.len()), None | Some(b'.')) {
        return 0;
    }
    if name.starts_with(first) {
        return 1;
    }
    match memmem::find(name, first) {
        Some(p) if p > 0 && !name[p - 1].is_ascii_alphanumeric() => 2,
        _ => 3,
    }
}

pub fn fixed_drives() -> Vec<String> {
    const FIXED: u32 = 3;
    let mask = unsafe { GetLogicalDrives() };
    (0..26u8)
        .filter(|i| mask & (1 << i) != 0)
        .map(|i| format!("{}:\\", (b'A' + i) as char))
        .filter(|r| {
            let w: Vec<u16> = r.encode_utf16().chain([0]).collect();
            unsafe { GetDriveTypeW(w.as_ptr()) == FIXED }
        })
        .collect()
}
