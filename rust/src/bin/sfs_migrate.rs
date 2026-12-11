//! `sfs_migrate`：把 Go 版 `sfs` 的索引文件读进来，转成 Rust 自己的快照（`SFSIDX01`）。
//!
//! 为什么需要它：Rust 版 `sfsd` 的快照格式与 Go 不兼容，切生产时若直接跑 `sfsd`，
//! 就会把整块盘重扫一遍（1M 节点约 14.6s，冷盘更久）。这个工具读 Go 的
//! `index.db`（`IDXGO126`）+ `index.db.N.delta`（`DLTGO001`），重建成 Rust 引擎
//! 并落一份快照，之后 `sfsd` 启动就是热启动。
//!
//! 用法：
//! ```bash
//! sfs_migrate --go /opt/sfs/index.db --root /mnt/data --out /opt/sfs/index.rust.db
//! ```
//!
//! 说明：
//! - **跳过 Go 的 `index.wal`**：它只在 Go 非正常退出时存在，且格式是 42 字节定长 + 名字；
//!   这里不解析，缺的变更由上线后的一次对账/watch 补回来（启动日志会明确提示）。
//! - Go 的「无效文件名」节点（`Invalid`，没有父节点）不迁，迁移完会打印条数。
//! - 目录大小不取 Go 的值，重建时按子树重算（Go 的目录 Size 是累计值，直接抄会重复累加）。

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::PathBuf;

use sfs_index::engine::Engine;
use sfs_index::persist::snapshot;

const GO_MAGIC: &[u8; 8] = b"IDXGO126";
const GO_DELTA_MAGIC: &[u8; 8] = b"DLTGO001";
const IS_DIR_MASK: u64 = 1 << 63;

/// 取路径最后一段（basename）。Go 快照里存的是全路径，而 Rust 结构层存 basename，
/// 完整路径由父链拼出来（和扫盘路径一致）。
fn base_name(path: &str) -> &str {
    let t = path.trim_end_matches('/');
    match t.rsplit_once('/') {
        Some((_, b)) if !b.is_empty() => b,
        _ => t,
    }
}

#[derive(Clone)]
struct GoNode {
    id: u64,
    parent: u64,
    size: i64,
    mtime_s: i64,
    /// Go 快照里的纳秒级 mtime：迁移时不需要（只落秒级），留着是为了对齐 50 字节头。
    #[allow(dead_code)]
    mtime_ns: i64,
    is_dir: bool,
    invalid: bool,
    path: String,
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut go_base: Option<PathBuf> = None;
    let mut root = String::new();
    let mut out: Option<PathBuf> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--dump" => i += 1,
            "--go" => {
                go_base = Some(PathBuf::from(args.get(i + 1).cloned().unwrap_or_default()));
                i += 2;
            }
            "--root" => {
                root = args.get(i + 1).cloned().unwrap_or_default();
                i += 2;
            }
            "--out" => {
                out = Some(PathBuf::from(args.get(i + 1).cloned().unwrap_or_default()));
                i += 2;
            }
            other => {
                eprintln!("未知参数 {other}");
                usage();
                std::process::exit(2);
            }
        }
    }
    let (Some(go_base), Some(out)) = (go_base, out) else {
        usage();
        std::process::exit(2);
    };
    if root.is_empty() {
        usage();
        std::process::exit(2);
    }
    let root = root.trim_end_matches('/').to_string();

    let t0 = std::time::Instant::now();
    let mut nodes: HashMap<u64, GoNode> = HashMap::new();
    match read_go_snapshot(&go_base, &mut nodes) {
        Ok(n) => eprintln!("[migrate] 读基线 {} 条，{}ms", n, t0.elapsed().as_millis()),
        Err(e) => {
            eprintln!("[migrate] 读基线失败: {e}");
            std::process::exit(1);
        }
    }
    let mut applied = 0usize;
    for (seq, path) in list_go_deltas(&go_base) {
        match read_go_delta(&path, &mut nodes) {
            Ok(()) => applied += 1,
            Err(e) => eprintln!("[migrate] 增量 {seq} 读取失败，跳过: {e}"),
        }
    }
    if applied > 0 {
        eprintln!("[migrate] 应用 {applied} 份增量，当前 {} 条，{}ms", nodes.len(), t0.elapsed().as_millis());
    }

    // 父子关系：Go 的 ParentID 可能指向已删节点，这种孤儿丢进「找不到父」计数
    let mut children: HashMap<u64, Vec<u64>> = HashMap::with_capacity(nodes.len() / 8);
    let mut root_id: Option<u64> = None;
    for (id, n) in &nodes {
        if n.path == root {
            root_id = Some(*id);
        }
        children.entry(n.parent).or_default().push(*id);
    }
    let Some(root_id) = root_id else {
        eprintln!("[migrate] 索引里找不到根 {root}（--root 要和 Go 的 roots 一致）");
        std::process::exit(1);
    };

    // 只迁根目录这棵树；DFS 先序分配紧凑 id（Rust 的 id 是数组下标，不能带空洞）
    let mut engine = Engine::new(1 << 16);
    let mut order: HashMap<u64, u32> = HashMap::with_capacity(nodes.len());
    let root_node = nodes[&root_id].clone();
    let root_dense = engine.push_node(&root_node.path, 0, 0, root_node.mtime_s, true);
    order.insert(root_id, root_dense);
    let mut stack: Vec<(u64, u32)> = vec![(root_id, root_dense)];
    let mut invalid = 0usize;
    let mut orphan = 0usize;
    while let Some((go_id, dense_parent)) = stack.pop() {
        let kids = match children.get(&go_id) {
            Some(k) => k.clone(),
            None => continue,
        };
        for kid in kids {
            let n = match nodes.get(&kid) {
                Some(n) => n,
                None => continue,
            };
            if kid == go_id {
                continue;
            }
            let size = if n.is_dir { 0 } else { n.size.max(0) as u64 };
            // 结构层存 basename：读 Go 的全路径时只取最后一段。若照抄全路径，
            // "部" 这类关键词会把整棵子树都算成命中（实测 1 条 vs 202080 条）。
            let dense = engine.push_node(base_name(&n.path), dense_parent, size, n.mtime_s, n.is_dir);
            order.insert(kid, dense);
            if n.is_dir {
                stack.push((kid, dense));
            }
            invalid += n.invalid as usize;
        }
    }
    for n in nodes.values() {
        if !order.contains_key(&n.id) && !n.invalid {
            orphan += 1;
        }
    }

    // --dump：只打印读到的节点（调试用，不写快照）
    if std::env::args().any(|a| a == "--dump") {
        let mut all: Vec<&GoNode> = nodes.values().collect();
        all.sort_by_key(|n| n.id);
        for n in all {
            eprintln!(
                "{:>20} parent={:<20} dir={} invalid={} path={}",
                n.id, n.parent, n.is_dir, n.invalid, n.path
            );
        }
        return;
    }

    // 两遍扫描直构 CSR + 目录大小 + 排序数组（等价 Go 的 RebuildAllIndexes）
    let t1 = std::time::Instant::now();
    engine.finish_build();
    eprintln!(
        "[migrate] 重建倒排与派生字段 {}ms，{} 节点（跳过 {} 无效名 / {} 孤儿）",
        t1.elapsed().as_millis(),
        engine.store.len(),
        invalid,
        orphan
    );

    let t2 = std::time::Instant::now();
    match snapshot::save(&mut engine, &[root.clone()], &out) {
        Ok(bytes) => eprintln!(
            "[migrate] 快照已写 {}（{:.1}MB），{}ms；总计 {}ms",
            out.display(),
            bytes as f64 / 1048576.0,
            t2.elapsed().as_millis(),
            t0.elapsed().as_millis()
        ),
        Err(e) => {
            eprintln!("[migrate] 写快照失败: {e}");
            std::process::exit(1);
        }
    }
}

fn usage() {
    eprintln!("用法: sfs_migrate --go <Go 的 index.db> --root <根目录> --out <Rust 快照路径>");
}

/// 读 Go 的全量基线（`IDXGO126`）：magic | count u32 | [50 字节头 + u16 名字长度 + 名字] *。
fn read_go_snapshot(path: &std::path::Path, out: &mut HashMap<u64, GoNode>) -> Result<usize, String> {
    let f = File::open(path).map_err(|e| format!("打开 {} 失败: {e}", path.display()))?;
    let mut br = BufReader::with_capacity(1 << 20, f);
    let mut buf = vec![0u8; 64];
    br.read_exact(&mut buf[..8]).map_err(|e| format!("读 magic: {e}"))?;
    if &buf[..8] != GO_MAGIC {
        return Err(format!(
            "不是 Go 的索引文件（magic 期望 {:?}）",
            std::str::from_utf8(GO_MAGIC).unwrap()
        ));
    }
    br.read_exact(&mut buf[..4]).map_err(|e| format!("读 count: {e}"))?;
    let count = u32::from_le_bytes(buf[..4].try_into().unwrap()) as usize;
    let mut n = 0usize;
    for _ in 0..count {
        match read_go_node(&mut br, &mut buf) {
            Ok(node) => {
                n += 1;
                out.insert(node.id, node);
            }
            Err(_) => break, // 尾部截断：Go 写到一半被 kill 的情形
        }
    }
    Ok(n)
}

fn read_go_node(br: &mut BufReader<File>, buf: &mut [u8]) -> Result<GoNode, String> {
    br.read_exact(&mut buf[..50]).map_err(|e| format!("读节点头: {e}"))?;
    let id = u64::from_le_bytes(buf[0..8].try_into().unwrap());
    let parent = u64::from_le_bytes(buf[8..16].try_into().unwrap());
    let size = i64::from_le_bytes(buf[16..24].try_into().unwrap());
    let mtime_s = i64::from_le_bytes(buf[24..32].try_into().unwrap());
    let mtime_ns = i64::from_le_bytes(buf[32..40].try_into().unwrap());
    let invalid = (buf[40] & 0x01) != 0;
    let name_len = u16::from_le_bytes(buf[48..50].try_into().unwrap()) as usize;
    let mut name = vec![0u8; name_len];
    br.read_exact(&mut name).map_err(|e| format!("读节点名: {e}"))?;
    Ok(GoNode {
        id,
        parent,
        size,
        mtime_s,
        mtime_ns,
        is_dir: id & IS_DIR_MASK != 0,
        invalid,
        path: String::from_utf8_lossy(&name).into_owned(),
    })
}

/// 列出 Go 的增量段 `index.db.N.delta`（升序）。
fn list_go_deltas(base: &std::path::Path) -> Vec<(u32, PathBuf)> {
    let dir = base.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from("."));
    let prefix = format!(
        "{}.",
        base.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    );
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(mid) = name.strip_prefix(&prefix).and_then(|s| s.strip_suffix(".delta")) else {
                continue;
            };
            if let Ok(seq) = mid.parse::<u32>() {
                out.push((seq, e.path()));
            }
        }
    }
    out.sort_unstable_by_key(|(s, _)| *s);
    out
}

/// 读一份 Go 增量段（`DLTGO001`）：magic | ver u32 | upserts u32 | deletes u32 | 节点… | id u64…
fn read_go_delta(path: &std::path::Path, nodes: &mut HashMap<u64, GoNode>) -> Result<(), String> {
    let f = File::open(path).map_err(|e| format!("打开 {} 失败: {e}", path.display()))?;
    let mut br = BufReader::with_capacity(1 << 18, f);
    let mut buf = vec![0u8; 64];
    br.read_exact(&mut buf[..8]).map_err(|e| format!("读 magic: {e}"))?;
    if &buf[..8] != GO_DELTA_MAGIC {
        return Err("不是 Go 的增量文件（magic 期望 DLTGO001）".to_string());
    }
    br.read_exact(&mut buf[..4]).map_err(|e| format!("读版本: {e}"))?;
    let ver = u32::from_le_bytes(buf[..4].try_into().unwrap());
    if ver != 1 {
        return Err(format!("增量版本 {ver} 不认识"));
    }
    br.read_exact(&mut buf[..4]).map_err(|e| format!("读 upsert 数: {e}"))?;
    let upserts = u32::from_le_bytes(buf[..4].try_into().unwrap());
    br.read_exact(&mut buf[..4]).map_err(|e| format!("读 delete 数: {e}"))?;
    let deletes = u32::from_le_bytes(buf[..4].try_into().unwrap());
    for _ in 0..upserts {
        let node = read_go_node(&mut br, &mut buf)?;
        nodes.insert(node.id, node);
    }
    for _ in 0..deletes {
        br.read_exact(&mut buf[..8]).map_err(|e| format!("读删除 id: {e}"))?;
        let id = u64::from_le_bytes(buf[..8].try_into().unwrap());
        nodes.remove(&id);
        nodes.remove(&(id | IS_DIR_MASK));
    }
    Ok(())
}
