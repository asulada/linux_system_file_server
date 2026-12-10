//! 增量段（delta）：把 checkpoint 时的活动日志封存成 `index.db.N.delta`。
//!
//! 对齐 Go 的 `main/file_delta.go`：全量基线要重写整个索引（1M 节点约 350MB、0.7–1.4s），
//! 所以 WAL 阈值一高就会「日志长期不清、重启重放几十万条」。增量段只留「自上次基线以来
//! 动过的节点」，让 checkpoint 便宜到可以每 5 分钟做一次。
//!
//! 与 Go 的差异：Go 用独立的 `SaveDelta` 序列化脏集合（`DLTGO001`，每节点 50 字节 + 名字）；
//! 我们的活动日志本来就是这个内容，所以封存 = 改魔数 + rename（`Wal::seal`），
//! 不解析、不重编码。代价是增量段里可能有「同一节点多次 upsert」和「已删节点的旧 upsert」，
//! 重放时后者会被 delete 覆盖（重放顺序保证语义正确）。
//!
//! 合并判据（`should_merge`）与 Go 一致：
//! - **体积**是主判据：增量总量 × ratio > 基线大小 → 合并（重写基线、删掉所有增量段）；
//! - **份数**是安全阀：`max_delta_files` 到顶就合并，防止「每份几 KB 但份数无限」。
//!
//! 份数不能当主判据（Go 的注释写得很清楚）：合并成本是重写整份索引，与增量内容多少无关；
//! 不合并的代价只是启动时多 open/read 几个小文件（微秒级）。

use std::fs;
use std::path::{Path, PathBuf};

/// 增量段路径：`{base}.{seq}.delta`。
pub fn delta_path(base: &Path, seq: u32) -> PathBuf {
    PathBuf::from(format!("{}.{seq}.delta", base.display()))
}

/// 列出已有的增量段序号，升序。
pub fn list(base: &Path) -> Vec<u32> {
    let dir = match base.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let prefix = match base.file_name() {
        Some(n) => format!("{}.", n.to_string_lossy()),
        None => return Vec::new(),
    };
    let mut seqs = Vec::new();
    let entries = match fs::read_dir(&dir) {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(mid) = name.strip_prefix(&prefix).and_then(|s| s.strip_suffix(".delta")) else {
            continue;
        };
        if let Ok(n) = mid.parse::<u32>() {
            seqs.push(n);
        }
    }
    seqs.sort_unstable();
    seqs
}

/// 增量段的全部路径（升序，可直接按序重放）。
pub fn paths(base: &Path) -> Vec<PathBuf> {
    list(base).into_iter().map(|s| delta_path(base, s)).collect()
}

/// 下一份增量段的序号（空链从 0 开始，与 Go 的 `index.db.0.delta` 对齐）。
pub fn next_seq(base: &Path) -> u32 {
    list(base).last().map(|s| s + 1).unwrap_or(0)
}

/// 增量段总字节数。
pub fn total_bytes(base: &Path) -> u64 {
    paths(base)
        .iter()
        .filter_map(|p| fs::metadata(p).ok().map(|m| m.len()))
        .sum()
}

/// 删掉所有增量段（合并成新基线之后调用）。
pub fn remove_all(base: &Path) -> std::io::Result<()> {
    for p in paths(base) {
        if let Err(e) = fs::remove_file(&p) {
            if e.kind() != std::io::ErrorKind::NotFound {
                return Err(e);
            }
        }
    }
    Ok(())
}


/// 是否该把增量链合并成新基线（体积主判据 + 份数安全阀），规则同 Go `shouldMergeDeltas`。
pub fn should_merge(base: &Path, ratio: u32, max_files: usize) -> bool {
    let seqs = list(base);
    if seqs.is_empty() {
        return false;
    }
    let total = total_bytes(base);
    // 基座缺失（首次冷启动）时体积判据无从比较，只靠份数兜底
    if let Ok(m) = fs::metadata(base) {
        if m.len() > 0 && total.saturating_mul(ratio.max(1) as u64) > m.len() {
            return true;
        }
    }
    seqs.len() >= max_files.max(1)
}
