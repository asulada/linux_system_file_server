//! 根目录的挂载身份：判断「挂回来的是不是同一块盘」。
//!
//! 对齐 Go 的 `main/file_watcher.go:88-200`：只看 `/proc/mounts` 里「有没有这个挂载点」
//! 挡不住 umount→mount 在采样间隔内跑完的情况，也分不清「同一块盘重挂」和「换了一块盘」。
//! 后者如果误判成前者，索引会继续描述另一块盘上并不存在的文件——所以这里额外采
//! 设备号、文件系统类型、挂载源、总块数四项身份，并落盘保存上一次的观测值。
//!
//! **判序有讲究**（照抄 Go 的 `sameDisk`）：挂载源优先，其次设备号，最后类型+源+块数。
//! loop/dm/USB 重新枚举、NFS/CIFS 重挂都会换设备号，只比 `st_dev` 会把「同一块盘」
//! 误判成换盘、白扫一遍全量。

use std::collections::HashMap;
use std::ffi::CString;
use std::path::Path;

/// 一次挂载观测的身份集合。字段都可比较，可直接 `==`。
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RootIdentity {
    /// `st_dev`
    #[serde(default)]
    pub dev: u64,
    /// `ext4` / `nfs4` / `cifs` / `tmpfs` …
    #[serde(default)]
    pub fstype: String,
    /// `/proc/mounts` 第一列：`/dev/disk/by-uuid/xxx`、`192.168.1.10:/export`
    #[serde(default)]
    pub source: String,
    /// 文件系统总字节数（`statfs` 的 `f_blocks * f_bsize`），用于挡住设备号撞车
    #[serde(default)]
    pub blocks: u64,
}

/// `/proc/mounts` 里包含 `path` 的最长挂载点 → `(挂载源, 文件系统类型)`。
fn mount_entry(path: &str) -> Option<(String, String)> {
    let data = std::fs::read_to_string("/proc/mounts").ok()?;
    let mut best: Option<(usize, String, String)> = None;
    for line in data.lines() {
        let mut it = line.split_whitespace();
        let (Some(source), Some(mp), Some(fstype)) = (it.next(), it.next(), it.next()) else {
            continue;
        };
        // 挂载点里的空格在 /proc/mounts 里写成 `\040`
        let mp = mp.replace("\\040", " ");
        let hit = mp == "/" || path == mp || path.starts_with(&format!("{mp}/"));
        if hit && best.as_ref().map(|(n, _, _)| mp.len() > *n).unwrap_or(true) {
            best = Some((mp.len(), source.to_string(), fstype.to_string()));
        }
    }
    best.map(|(_, s, f)| (s, f))
}

/// 采集一个根的挂载身份；路径不存在或无权限时返回 `None`。
pub fn probe_root(path: &str) -> Option<RootIdentity> {
    let md = std::fs::metadata(path).ok()?;
    use std::os::unix::fs::MetadataExt;
    let mut id = RootIdentity {
        dev: md.dev(),
        ..Default::default()
    };
    // statfs 只用来拿总块数，失败就算了（NFS 上的某些节点会返回 EPERM）
    let c = CString::new(path).ok()?;
    // SAFETY: `statfs` 只写它自己那块缓冲区，`c` 在调用期间一直有效。
    let mut sf: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut sf) } == 0 {
        id.blocks = (sf.f_blocks as u64).saturating_mul(sf.f_bsize as u64);
    }
    if let Some((source, fstype)) = mount_entry(path) {
        id.source = source;
        id.fstype = fstype;
    }
    Some(id)
}

/// 两次观测是不是同一个文件系统。顺序照抄 Go：源不同直接否，设备号相同直接认。
pub fn same_disk(a: &RootIdentity, b: &RootIdentity) -> bool {
    if !a.source.is_empty() && !b.source.is_empty() && a.source != b.source {
        return false;
    }
    if a.dev != 0 && a.dev == b.dev {
        return true;
    }
    if !a.fstype.is_empty() && !a.source.is_empty() && a.fstype == b.fstype && a.source == b.source
    {
        // 块数任一侧拿不到时跳过；都拿到就必须相等（resize 过视为换盘，安全方向）
        return a.blocks == 0 || b.blocks == 0 || a.blocks == b.blocks;
    }
    false
}

/// 上次观测到的身份（落盘），键是根的**绝对路径**。
pub fn load(path: &Path) -> HashMap<String, RootIdentity> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save(path: &Path, map: &HashMap<String, RootIdentity>) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(s) = serde_json::to_string_pretty(map) {
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, s).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

/// 所有根的挂载状态表：`ready` 是上一次观测到的「挂上没」，`ids` 是身份。
///
/// 监听线程会在收到 `IN_UNMOUNT` 时立刻把 `ready` 置否，这样即便 umount→mount
/// 在采样间隔内跑完（两次采样都是 true），也能从状态翻转里看出「挂回来过」。
pub struct MountTracker {
    pub ready: HashMap<String, bool>,
    pub ids: HashMap<String, RootIdentity>,
    /// 身份的落盘路径（`None` = 不落盘，等价于每次都「无历史记录」）
    file: Option<std::path::PathBuf>,
}

impl MountTracker {
    pub fn new(file: Option<std::path::PathBuf>) -> MountTracker {
        let ids = file.as_deref().map(load).unwrap_or_default();
        MountTracker {
            ready: HashMap::new(),
            ids,
            file,
        }
    }

    /// 记录一次观测，返回 `(上一次是否就绪, 上一次的身份)`。
    pub fn observe(&mut self, root: &str, ok: bool, id: Option<&RootIdentity>) -> (bool, RootIdentity) {
        let prev = *self.ready.get(root).unwrap_or(&ok);
        let old = self.ids.get(root).cloned().unwrap_or_default();
        self.ready.insert(root.to_string(), ok);
        if let Some(id) = id {
            if ok && *id != old {
                self.ids.insert(root.to_string(), id.clone());
                self.persist();
            }
        }
        (prev, old)
    }

    /// 内核说这块盘被卸载了：立刻置否，等采样或重挂事件把它翻回来。
    pub fn mark_down(&mut self, root: &str) {
        if let Some(v) = self.ready.get_mut(root) {
            *v = false;
        }
    }

    /// 忘掉某个根上次的挂载身份。用于「普通路径、当前没挂载」的启动：
    /// 索引内容是底层目录，以后第一次挂上盘不能拿旧身份冒充「同一块盘重挂」。
    pub fn forget_id(&mut self, root: &str) {
        if self.ids.remove(root).is_some() {
            self.persist();
        }
    }

    /// 哪个根包含这个路径（最长匹配）。`IN_UNMOUNT` 只给挂载点路径。
    pub fn root_of<'a>(roots: &'a [String], path: &str) -> Option<&'a String> {
        roots
            .iter()
            .filter(|r| r.as_str() == path || path.starts_with(&format!("{r}/")))
            .max_by_key(|r| r.len())
    }

    fn persist(&self) {
        if let Some(f) = &self.file {
            save(f, &self.ids);
        }
    }
}
