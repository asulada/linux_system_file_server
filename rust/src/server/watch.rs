//! inotify 监听 + 增量重建（对应 Go 的 `main/file_watcher.go`）。
//!
//! 与 Go 的差别（都是有意为之）：
//! - Go 用 fsnotify 并对每个事件做精细的「插一个 / 删一个」，我们按**目录**做对账：
//!   把脏目录的磁盘内容与索引里的子项比一遍，缺的补、多的删、变了的改。代码短得多，
//!   结果一致，代价是一次对账要 readdir 整个脏目录。
//! - 事件在 `debounce` 窗口内合并，一次对账处理一批。
//! - `IN_Q_OVERFLOW`（内核队列溢出）时对全部根目录做全量重建，语义等同 Go 的 rescan。

use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use super::index::Service;

const WATCH_MASK: u32 = libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_MODIFY
    | libc::IN_ATTRIB
    | libc::IN_MOVED_FROM
    | libc::IN_MOVED_TO
    | libc::IN_CLOSE_WRITE
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF;

/// 监听表：`wd → 目录路径`（事件只带 wd，inotify 没有反查 API）。
struct WatchSet {
    fd: i32,
    by_wd: HashMap<i32, String>,
    by_path: HashSet<String>,
}

impl WatchSet {
    fn add(&mut self, dir: &str) {
        if !self.by_path.insert(dir.to_string()) {
            return;
        }
        let c = match CString::new(dir.as_bytes()) {
            Ok(c) => c,
            Err(_) => {
                self.by_path.remove(dir);
                return;
            }
        };
        let wd = unsafe { libc::inotify_add_watch(self.fd, c.as_ptr(), WATCH_MASK) };
        if wd < 0 {
            self.by_path.remove(dir);
            return;
        }
        self.by_wd.insert(wd, dir.to_string());
    }

    fn forget(&mut self, wd: i32) -> Option<String> {
        let p = self.by_wd.remove(&wd);
        if let Some(p) = &p {
            self.by_path.remove(p);
        }
        p
    }

    /// 目录被改名/搬动：inotify 只给 wd（它跟 inode 走，不变），路径得自己改。
    /// 不改的话，之后这个目录里的任何事件都会按旧路径去对账，等于白跑。
    fn rename_prefix(&mut self, old: &str, new: &str) {
        let mut changed: Vec<(i32, String)> = Vec::new();
        for (wd, p) in self.by_wd.iter() {
            if p == old {
                changed.push((*wd, new.to_string()));
            } else if let Some(rest) = p.strip_prefix(old) {
                if rest.starts_with('/') {
                    changed.push((*wd, format!("{new}{rest}")));
                }
            }
        }
        for (wd, np) in changed {
            if let Some(op) = self.by_wd.insert(wd, np.clone()) {
                self.by_path.remove(&op);
            }
            self.by_path.insert(np);
        }
    }
}

/// 启动监听线程（监听当前所有根目录）。
pub fn spawn(svc: Arc<Service>, debounce: Duration) -> std::io::Result<()> {
    spawn_for(svc, debounce, None)
}

/// `spawn` 的显式版本：`only = Some(roots)` 时只挂这些根（盘后挂载时补挂用，
/// 避免把已经挂过的目录再 add 一遍导致事件翻倍）。
pub fn spawn_for(svc: Arc<Service>, debounce: Duration, only: Option<Vec<String>>) -> std::io::Result<()> {
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut ws = WatchSet {
        fd,
        by_wd: HashMap::new(),
        by_path: HashSet::new(),
    };
    let roots = match only {
        Some(r) => r,
        None => svc.roots_snapshot(),
    };
    {
        let e = match svc.engine.read() {
            Ok(e) => e,
            Err(p) => p.into_inner(),
        };
        for root in roots {
            if let Some(id) = super::tree::resolve(&e, &super::tree::clean_path(&root)) {
                let mut stack = vec![id];
                while let Some(cur) = stack.pop() {
                    ws.add(&Service::path_of(&e, cur));
                    let mut c = e.store.first_child[cur as usize];
                    while c != crate::node::NO_NODE {
                        if e.store.is_dir[c as usize] {
                            stack.push(c);
                        }
                        c = e.store.next_sibling[c as usize];
                    }
                }
            }
        }
    }
    eprintln!("[sfsd] inotify 就绪：监听 {} 个目录", ws.by_path.len());

    thread::Builder::new()
        .name("sfsd-watch".into())
        .spawn(move || event_loop(ws, svc, debounce))
        .map(|_| ())
}

fn event_loop(mut ws: WatchSet, svc: Arc<Service>, debounce: Duration) {
    let mut buf = vec![0u8; 64 * 1024];
    let mut dirty: HashSet<String> = HashSet::new();
    let mut last_event = Instant::now();
    let mut pending_dir_move: HashMap<u32, String> = HashMap::new(); // cookie → 旧全路径
    let mut pending_moves: HashMap<u32, (String, Instant)> = HashMap::new(); // cookie → 全路径
    // 删除原因：全路径 → `deleted` / `moved_out`（没登记的对账按 `reconcile` 记）
    let mut reasons: HashMap<String, &'static str> = HashMap::new();
    let mut overflow = false;

    loop {
        let n = unsafe {
            libc::read(
                ws.fd,
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len() as libc::size_t,
            )
        };

        if n > 0 {
            let mut off = 0usize;
            while off + std::mem::size_of::<libc::inotify_event>() <= n as usize {
                let ev = unsafe { &*(buf.as_ptr().add(off) as *const libc::inotify_event) };
                let body = ev.len as usize;
                off += std::mem::size_of::<libc::inotify_event>() + body;

                if ev.mask & libc::IN_Q_OVERFLOW != 0 {
                    overflow = true;
                    continue;
                }
                let raw = &buf[off - body..off];
                let end = raw.iter().position(|b| *b == 0).unwrap_or(raw.len());
                let name = String::from_utf8_lossy(&raw[..end]).to_string();

                let dir = match ws.by_wd.get(&ev.wd).cloned() {
                    Some(d) => d,
                    None => continue,
                };

                if !name.is_empty() {
                    let full = if dir.ends_with('/') {
                        format!("{dir}{name}")
                    } else {
                        format!("{dir}/{name}")
                    };
                    // 新目录立刻挂监听，否则它下面的变化会漏
                    if ev.mask & libc::IN_ISDIR != 0
                        && ev.mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0
                    {
                        ws.add(&full);
                    }
                    // 目录搬家：MOVED_FROM 记旧路径，配对到的 MOVED_TO 把整棵子树路径改掉
                    if ev.mask & libc::IN_ISDIR != 0 {
                        if ev.mask & libc::IN_MOVED_FROM != 0 {
                            pending_dir_move.insert(ev.cookie, full.clone());
                        } else if ev.mask & libc::IN_MOVED_TO != 0 {
                            if let Some(old) = pending_dir_move.remove(&ev.cookie) {
                                ws.rename_prefix(&old, &full);
                            }
                        }
                    }
                    // 删除原因登记（对齐 Go 的 deleteReasonDeleted/deleteReasonMoved）：
                    // IN_DELETE = 真删了；MOVED_FROM 在 100ms 内没配上 MOVED_TO = 搬出监控区
                    if ev.mask & libc::IN_DELETE != 0 {
                        reasons.insert(full.clone(), "deleted");
                    }
                    if ev.mask & libc::IN_MOVED_FROM != 0 {
                        pending_moves.insert(ev.cookie, (full.clone(), Instant::now()));
                    } else if ev.mask & libc::IN_MOVED_TO != 0 {
                        pending_moves.remove(&ev.cookie);
                    }
                }

                // 被监听的目录自己没了 / 被搬走：内核会自动摘掉监听，这里同步忘掉它，
                // 并且要对账它的父目录（子项要从索引里删掉）
                if ev.mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF) != 0 {
                    if let Some(gone) = ws.forget(ev.wd) {
                        if let Some((parent, _)) = gone.rsplit_once('/') {
                            dirty.insert(parent.to_string());
                        }
                    }
                    continue;
                }

                // 变的永远是「名字所在的那个目录」，对账也按目录做
                dirty.insert(dir);
            }
            last_event = Instant::now();
        }

        if !dirty.is_empty() && last_event.elapsed() >= debounce {
            let stats = if overflow {
                overflow = false;
                reasons.clear();
                pending_moves.clear();
                let roots: Vec<String> = svc.roots_snapshot();
                svc.rebuild_all(&roots)
            } else {
                // 等 100ms 还没配上 MOVED_TO 的 MOVED_FROM，判为「搬出监控区」
                let now = Instant::now();
                let stale: Vec<u32> = pending_moves
                    .iter()
                    .filter(|(_, (_, t))| now.duration_since(*t) >= Duration::from_millis(100))
                    .map(|(c, _)| *c)
                    .collect();
                for c in stale {
                    if let Some((p, _)) = pending_moves.remove(&c) {
                        reasons.insert(p, "moved_out");
                    }
                }
                let mut list: Vec<String> = dirty.iter().cloned().collect();
                list.sort();
                let r = svc.reconcile_reasoned(&list, &reasons);
                reasons.clear();
                r
            };
            dirty.clear();
            if stats.changed > 0 {
                eprintln!(
                    "[sfsd] 增量更新：{} 个目录、新增 {}、删除 {}、修改 {}、耗时 {:.1}ms",
                    stats.dirs, stats.added, stats.removed, stats.touched, stats.elapsed_ms
                );
                // 有删除才可能攒下墓碑；阈值不满足时这里只是一次读锁
                if stats.removed > 0 {
                    if let Some((before, after)) = svc.maybe_compact() {
                        eprintln!("[sfsd] 墓碑回收：{} → {} 个节点", before, after);
                    }
                }
            }
        }

        thread::sleep(Duration::from_millis(20));
    }
}
