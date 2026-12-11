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

    /// 整棵子树搬出监控区：把以 `root` 开头的所有 wd 一起忘掉。
    fn forget_tree(&mut self, root: &str) {
        let gone: Vec<i32> = self
            .by_wd
            .iter()
            .filter(|(_, p)| p.as_str() == root || p.strip_prefix(root).is_some_and(|r| r.starts_with('/')))
            .map(|(wd, _)| *wd)
            .collect();
        for wd in gone {
            self.forget(wd);
        }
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

/// 事件循环：**逐路径**处理（对齐 Go 的 `Upsert` / `Remove` / `RenameNode`）。
///
/// 只认「哪个路径变了」，不按目录做对账——对账的代价是 O(目录条目数)，
/// 真有 8 万条一次就要 20s，跑在这条读线程上会让内核队列（16384 条）直接溢出。
fn event_loop(mut ws: WatchSet, svc: Arc<Service>, _debounce: Duration) {
    let mut buf = vec![0u8; 64 * 1024];
    // cookie → (旧全路径, 时刻)。MOVED_FROM 后 100ms 内配不到 MOVED_TO 就是「搬出监控区」
    let mut pending_moves: HashMap<u32, (String, Instant)> = HashMap::new();
    let mut overflow_warned = false;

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
                let raw = &buf[off - body..off];
                let end = raw.iter().position(|b| *b == 0).unwrap_or(raw.len());
                let name = String::from_utf8_lossy(&raw[..end]).to_string();

                // 内核队列溢出：丢的是「哪些路径变了」，索引与磁盘从此可能不一致。
                // 这里只报一次，不自动重建——重建要重扫整盘，期间事件继续堆，永远追不上。
                if ev.mask & libc::IN_Q_OVERFLOW != 0 {
                    if !overflow_warned {
                        overflow_warned = true;
                        eprintln!(
                            "[sfsd] inotify 队列溢出：已丢弃部分事件，索引可能与磁盘不一致（重启可全量重建）"
                        );
                    }
                    continue;
                }
                if ev.mask & libc::IN_UNMOUNT != 0 {
                    // 内核卸载了这块盘：立刻把根记成不可用。只靠 60s 采样的话，
                    // umount→mount 在一次间隔内跑完（两次采样都是 true）就看不见。
                    if let Some(d) = ws.by_wd.get(&ev.wd).cloned() {
                        match svc.mark_unmounted(&d) {
                            Some(root) => eprintln!(
                                "[sfsd] 挂载点被卸载（IN_UNMOUNT），索引冻结等恢复：{root}"
                            ),
                            None => eprintln!("[sfsd] 挂载点被卸载：{d}"),
                        }
                    }
                    ws.forget(ev.wd);
                    continue;
                }
                if ev.mask & libc::IN_IGNORED != 0 {
                    ws.forget(ev.wd);
                    continue;
                }
                let dir = match ws.by_wd.get(&ev.wd).cloned() {
                    Some(d) => d,
                    None => continue,
                };
                // 注意：`IN_DELETE_SELF` / `IN_MOVE_SELF` 这里**不**摘监听映射。
                // 目录只是被改名/搬走时，wd 跟 inode 走、依然有效，摘掉映射会让它
                // 之后的子项事件全被丢掉；真正没了时内核会补一个 `IN_IGNORED`。
                if name.is_empty() {
                    continue;
                }
                let full = if dir.ends_with('/') {
                    format!("{dir}{name}")
                } else {
                    format!("{dir}/{name}")
                };
                let isdir = ev.mask & libc::IN_ISDIR != 0;
                if ev.mask & libc::IN_MOVED_FROM != 0 {
                    pending_moves.insert(ev.cookie, (full, Instant::now()));
                    continue;
                }
                if ev.mask & libc::IN_MOVED_TO != 0 {
                    match pending_moves.remove(&ev.cookie) {
                        Some((old, _)) => {
                            // 目录搬家：inotify 的 wd 跟 inode 走，映射里的旧路径得自己改
                            if isdir {
                                ws.rename_prefix(&old, &full);
                            }
                            // 旧路径没在索引里（比如搬之前就没索引到）：按新节点补
                            if !svc.event_rename(&old, &full) {
                                if isdir {
                                    ws.add(&full);
                                    for d in svc.event_upsert(&full) {
                                        ws.add(&d);
                                    }
                                } else {
                                    svc.event_upsert(&full);
                                }
                            }
                        }
                        None => {
                            // 从监控区外搬进来：当新节点处理（目录还要补扫子树）
                            if isdir {
                                ws.add(&full);
                                for d in svc.event_upsert(&full) {
                                    ws.add(&d);
                                }
                            } else {
                                svc.event_upsert(&full);
                            }
                        }
                    }
                    continue;
                }
                if ev.mask & libc::IN_DELETE != 0 {
                    svc.event_remove(&full, "deleted");
                    continue;
                }
                if ev.mask & libc::IN_CREATE != 0 {
                    if isdir {
                        ws.add(&full);
                        for d in svc.event_upsert(&full) {
                            ws.add(&d);
                        }
                    } else {
                        // 刚 CREATE 的文件可能还是 0 字节，先建节点，IN_CLOSE_WRITE 再刷大小
                        svc.event_upsert(&full);
                    }
                    continue;
                }
                // 写完 / 属性变 / 目录 mtime 变：刷 size+mtime（与 Go 一致，以磁盘为准）
                if ev.mask & (libc::IN_CLOSE_WRITE | libc::IN_MODIFY | libc::IN_ATTRIB) != 0 {
                    svc.event_upsert(&full);
                }
            }
        }

        // 一次 `read` 返回的事件 = 一批变更（防抖窗口内往往几十上百个）。
        // 这批的 WAL 记录一起落盘一次，相当于 Go 那边 bufio 攒满才写；不同处是我们
        // 的批边界是「事件批」而不是 32KB，所以 churn 再高也不会攒到下一轮才丢。
        if n > 0 {
            svc.flush_wal();
        }

        // 100ms 还没配上 MOVED_TO 的 MOVED_FROM：判为「搬出监控区」，按 moved_out 删掉
        if !pending_moves.is_empty() {
            let now = Instant::now();
            let stale: Vec<u32> = pending_moves
                .iter()
                .filter(|(_, (_, t))| now.duration_since(*t) >= Duration::from_millis(100))
                .map(|(c, _)| *c)
                .collect();
            if !stale.is_empty() {
                let mut removed = 0;
                for c in stale {
                    if let Some((p, _)) = pending_moves.remove(&c) {
                        ws.forget_tree(&p);
                        if svc.event_remove(&p, "moved_out") {
                            removed += 1;
                        }
                    }
                }
                if removed > 0 {
                    eprintln!("[sfsd] 移出监控区：{removed} 个节点已从索引删除");
                }
            }
        }

        // 挂载恢复（巡检线程判定「同一块盘」）后会往这里投一个根：
        // 卸载时内核把这块盘上所有 wd 都摘了，重挂不会自动恢复，按索引重挂一遍即可。
        for root in svc.take_resync() {
            ws.forget_tree(&root);
            let dirs = svc.dir_paths_of(&root);
            for d in &dirs {
                ws.add(d);
            }
            eprintln!("[sfsd] 监听已重挂：{root}（{} 个目录）", dirs.len());
        }

        thread::sleep(Duration::from_millis(20));
    }
}
