//! 每个监控根目录的路径类型配置（`root-types.yaml`）。
//!
//! 首次启动自动为每个 root 生成一条记录，默认按当前是否挂载识别：
//! 是挂载点 → `mount`，否则 → `normal`。之后可以在文件里手动改成
//! `mount`（必须是挂载盘）或 `normal`（普通目录），重启 `sfsd` 生效。
//!
//! 文件位置由 `rootConfigPath` 指定；没配时放在 `-c` 配置文件同目录
//! （默认 `root-types.yaml`）。

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

pub const DEFAULT_FILE_NAME: &str = "root-types.yaml";

/// 一个根目录的索引门槛：
/// - `Mount`：必须是挂载点；未挂载时不索引，等挂上后自动接上（老行为）；
/// - `Normal`：普通路径；不要求挂载点，启动直接索引；运行中首次出现挂载点时清空重扫，
///   挂载点消失后冻结索引等恢复（与挂载盘模式的恢复语义一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RootMode {
    Mount,
    Normal,
}

impl RootMode {
    pub fn as_str(self) -> &'static str {
        match self {
            RootMode::Mount => "mount",
            RootMode::Normal => "normal",
        }
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct RootModes {
    #[serde(default)]
    pub roots: BTreeMap<String, RootMode>,
}

impl RootModes {
    /// 配置里每条 root 都有记录；缺失时按最保守的 `Mount` 处理。
    pub fn get(&self, root: &str) -> RootMode {
        self.roots.get(root).copied().unwrap_or(RootMode::Mount)
    }
}

const HEADER: &str = "\
# 由 sfsd 自动生成/维护：每个监控根目录的路径类型。\n\
#   mount  = 挂载盘路径：必须是挂载点；未挂载时不索引，挂上后自动接上。\n\
#   normal = 普通路径：不要求挂载点，启动后直接索引；首次出现挂载点时清空重扫，\n\
#            挂载点消失后冻结索引等恢复。\n\
# 运行中检测到挂载会把对应 root 自动改为 mount；挂载点消失不会改回来。\n\
# 修改后重启 sfsd 生效；不要删除这里的 roots: 段。\n";

#[derive(Debug)]
pub struct EnsureResult {
    pub modes: RootModes,
    /// 配置文件此前不存在、且本次成功写出。
    pub created: bool,
    /// 本次补进配置的根（首次生成时就是全部 root）。
    pub added: Vec<(String, RootMode)>,
    /// 文件写失败时的错误文本（不阻断服务，本次仍按内存里的模式跑）。
    pub write_error: Option<String>,
}

pub fn ensure(path: &Path, roots: &[String]) -> Result<EnsureResult, String> {
    ensure_with(path, roots, |r| {
        if super::is_mount_ready(r) {
            RootMode::Mount
        } else {
            RootMode::Normal
        }
    })
}

fn ensure_with<F>(path: &Path, roots: &[String], detect: F) -> Result<EnsureResult, String>
where
    F: Fn(&str) -> RootMode,
{
    let (mut modes, existed) = match std::fs::read_to_string(path) {
        Ok(text) => {
            let modes = if text.trim().is_empty() {
                RootModes::default()
            } else {
                serde_yaml::from_str::<RootModes>(&text)
                    .map_err(|e| format!("解析根路径配置 {} 失败: {e}", path.display()))?
            };
            (modes, true)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => (RootModes::default(), false),
        Err(e) => return Err(format!("读取根路径配置 {} 失败: {e}", path.display())),
    };

    let mut added = Vec::new();
    for r in roots {
        if !modes.roots.contains_key(r) {
            let mode = detect(r);
            modes.roots.insert(r.clone(), mode);
            added.push((r.clone(), mode));
        }
    }

    let mut created = false;
    let mut write_error = None;
    if !existed || !added.is_empty() {
        match write_file(path, &modes) {
            Ok(()) => created = !existed,
            Err(e) => write_error = Some(e),
        }
    }
    Ok(EnsureResult {
        modes,
        created,
        added,
        write_error,
    })
}

/// 运行中检测到挂载后回写配置：把该 root 的类型改成 `mount`。
/// 已经是 `mount` 时不写文件（返回 `Ok(false)`）。
pub fn set_mode(path: &Path, root: &str, mode: RootMode) -> Result<bool, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("读取根路径配置 {} 失败: {e}", path.display()))?;
    let mut modes = if text.trim().is_empty() {
        RootModes::default()
    } else {
        serde_yaml::from_str::<RootModes>(&text)
            .map_err(|e| format!("解析根路径配置 {} 失败: {e}", path.display()))?
    };
    if modes.roots.get(root).copied() == Some(mode) {
        return Ok(false);
    }
    modes.roots.insert(root.to_string(), mode);
    write_file(path, &modes)?;
    Ok(true)
}

fn write_file(path: &Path, modes: &RootModes) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("建目录 {} 失败: {e}", dir.display()))?;
        }
    }
    let body = serde_yaml::to_string(modes)
        .map_err(|e| format!("序列化根路径配置 {} 失败: {e}", path.display()))?;
    let mut tmp_os = path.as_os_str().to_os_string();
    tmp_os.push(".tmp");
    let tmp = std::path::PathBuf::from(tmp_os);
    std::fs::write(&tmp, format!("{HEADER}{body}"))
        .map_err(|e| format!("写 {} 失败: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("替换 {} 失败: {e}", path.display()))?;
    Ok(())
}

/// 哪些 root 本次可以索引、哪些等待挂载。
pub fn partition<F>(roots: &[String], modes: &RootModes, mount_ready: F) -> (Vec<String>, Vec<String>)
where
    F: Fn(&str) -> bool,
{
    let mut ready = Vec::new();
    let mut pending = Vec::new();
    for r in roots {
        match modes.get(r) {
            RootMode::Normal => ready.push(r.clone()),
            RootMode::Mount => {
                if mount_ready(r) {
                    ready.push(r.clone());
                } else {
                    pending.push(r.clone());
                }
            }
        }
    }
    (ready, pending)
}

/// 上次启动时实际生效的根类型（落在快照旁），用于识别「用户改了 root-types.yaml」。
pub fn load_applied(path: &Path) -> Option<RootModes> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn save_applied(path: &Path, modes: &RootModes) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("建目录 {} 失败: {e}", dir.display()))?;
        }
    }
    let body = serde_json::to_string_pretty(modes)
        .map_err(|e| format!("序列化根路径状态 {} 失败: {e}", path.display()))?;
    let mut tmp_os = path.as_os_str().to_os_string();
    tmp_os.push(".tmp");
    let tmp = std::path::PathBuf::from(tmp_os);
    std::fs::write(&tmp, body)
        .map_err(|e| format!("写 {} 失败: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("替换 {} 失败: {e}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_file(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sfs-rootcfg-{}-{}",
            std::process::id(),
            name
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(DEFAULT_FILE_NAME)
    }

    #[test]
    fn first_start_generates_each_root_and_keeps_manual_edits() {
        let path = temp_file("basic");
        let roots = vec!["/mnt/data".to_string(), "/srv/plain".to_string()];
        let r = ensure_with(&path, &roots, |p| {
            if p == "/mnt/data" {
                RootMode::Mount
            } else {
                RootMode::Normal
            }
        })
        .unwrap();
        assert!(r.created);
        assert_eq!(r.added.len(), 2);
        assert_eq!(r.modes.get("/mnt/data"), RootMode::Mount);
        assert_eq!(r.modes.get("/srv/plain"), RootMode::Normal);
        let text = std::fs::read_to_string(&path).unwrap();
        let parsed: RootModes = serde_yaml::from_str(&text).unwrap();
        assert_eq!(parsed.get("/mnt/data"), RootMode::Mount);
        assert_eq!(parsed.get("/srv/plain"), RootMode::Normal);

        // 用户把 normal 改成 mount，并新增一个 root：已有修改不能被覆盖。
        let edited = format!(
            "{HEADER}roots:\n  /mnt/data: mount\n  /srv/plain: mount\n"
        );
        std::fs::write(&path, edited).unwrap();
        let roots2 = vec!["/srv/plain".to_string(), "/new/root".to_string()];
        let r2 = ensure_with(&path, &roots2, |_| RootMode::Normal).unwrap();
        assert!(!r2.created);
        assert_eq!(r2.added, vec![("/new/root".to_string(), RootMode::Normal)]);
        assert_eq!(r2.modes.get("/srv/plain"), RootMode::Mount);
        assert_eq!(r2.modes.get("/new/root"), RootMode::Normal);
        // 旧 root 的记录不会因为暂时从配置移除就被删掉。
        assert_eq!(r2.modes.get("/mnt/data"), RootMode::Mount);

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn invalid_mode_is_rejected() {
        let path = temp_file("invalid");
        std::fs::write(&path, "roots:\n  /data: maybe\n").unwrap();
        let err = ensure_with(&path, &["/data".to_string()], |_| RootMode::Normal).unwrap_err();
        assert!(err.contains("解析根路径配置"), "{err}");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn partition_treats_normal_as_ready_and_mount_as_gated() {
        let roots = vec!["/plain".to_string(), "/nas".to_string()];
        let mut modes = RootModes::default();
        modes.roots.insert("/plain".to_string(), RootMode::Normal);
        modes.roots.insert("/nas".to_string(), RootMode::Mount);
        let (ready, _pending) = partition(&roots, &modes, |r| r == "/nas");
        assert_eq!(ready, vec!["/plain".to_string(), "/nas".to_string()]);
        let (ready, pending) = partition(&roots, &modes, |_| false);
        assert_eq!(ready, vec!["/plain".to_string()]);
        assert_eq!(pending, vec!["/nas".to_string()]);
    }

    #[test]
    fn runtime_mount_updates_normal_to_mount_once() {
        let path = temp_file("setmode");
        std::fs::write(&path, format!("{HEADER}roots:\n  /data: normal\n")).unwrap();
        assert!(set_mode(&path, "/data", RootMode::Mount).unwrap());
        let text = std::fs::read_to_string(&path).unwrap();
        let parsed: RootModes = serde_yaml::from_str(&text).unwrap();
        assert_eq!(parsed.get("/data"), RootMode::Mount);
        assert!(!set_mode(&path, "/data", RootMode::Mount).unwrap());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn applied_modes_roundtrip() {
        let path = temp_file("applied").with_file_name("rootmode.applied.json");
        let mut modes = RootModes::default();
        modes.roots.insert("/a".to_string(), RootMode::Mount);
        modes.roots.insert("/b".to_string(), RootMode::Normal);
        save_applied(&path, &modes).unwrap();
        let got = load_applied(&path).unwrap();
        assert_eq!(got.get("/a"), RootMode::Mount);
        assert_eq!(got.get("/b"), RootMode::Normal);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
