//! 索引快照：整库二进制落盘 + 加载，用来跳过全量扫盘。
//!
//! 对齐 Go 的 `index.db`（`main/file_index.go` 的 `SaveSnapshot`/`LoadSnapshot`）：
//! 启动时若能加载且根目录列表一致，就不再 readdir + stat 整个盘；否则扫一次盘、
//! 扫完立刻写一份。格式见下方 `save`：
//!
//! ```text
//! magic "SFSIDX01" | version u32 | min_len u32 | max_len u32 | next_stable u64
//! n_nodes u32 | n_keys u32 | n_postings u32 | pool_len u64
//! roots: n u32 { len u32 | bytes }
//! alive u8[n] | name_off u32[n] | name_len u32[n] | parent u32[n]
//! first_child u32[n] | next_sibling u32[n] | size u64[n] | mtime i64[n]
//! is_dir u8[n] | stable u64[n]
//! pool bytes[pool_len]
//! keys u64[n_keys] | ent (start u32, count u32)[n_keys] | postings u32[n_postings]
//! checksum u64（FNV-1a over 以上全部字节）
//! ```
//!
//! 版本 2 起不再写已废弃的三份全库排序数组（`by_time/by_name/by_size`）。
//! 版本 1 仍可读取并忽略排序数组：49f2b49 之前写出的 v1 在尾部带 3×n×4 字节数组，
//! 之后误写空数组的 v1 尾部没有数组，两者都按节点/倒排数据直接加载。
//!
//! 写盘走 `.tmp` + `rename`，断电只会留下旧快照，不会读到半个文件。

use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::Path;

use crate::engine::Engine;
use crate::ngram::{Ent, NgramIndex};
use crate::node::NodeStore;
use crate::pool::NamePool;
use crate::sortidx::SortIndexes;

const MAGIC: &[u8; 8] = b"SFSIDX01";
const VERSION: u32 = 2;

/// 一次 checkpoint 的数据副本：**在读锁里拷出来，写盘时不再持任何锁**。
///
/// 拷完就与内存解耦：写盘期间发生的变更都会进 WAL（按 stable id 记），
/// 落盘成功后由调用方只丢掉快照已覆盖的那段 WAL 前缀，顺序不会乱。
pub struct Snapshot {
    pub min_len: u32,
    pub max_len: u32,
    pub next_stable: u64,
    pub roots: Vec<String>,
    pub alive: Vec<bool>,
    pub name_off: Vec<u32>,
    pub name_len: Vec<u32>,
    pub parent: Vec<u32>,
    pub first_child: Vec<u32>,
    pub next_sibling: Vec<u32>,
    pub size: Vec<u64>,
    pub mtime: Vec<i64>,
    pub is_dir: Vec<bool>,
    pub stable: Vec<u64>,
    pub pool: Vec<u8>,
    pub keys: Vec<u64>,
    pub ent: Vec<Ent>,
    pub postings: Vec<u32>,
}

impl Snapshot {
    /// 只读拷一份（1M 规模约 300MB memcpy，几十毫秒；峰值内存同期上涨同样多）。
    pub fn capture(engine: &Engine, roots: &[String]) -> Snapshot {
        let (alive, name_off, name_len, parent, first_child, next_sibling, size, mtime, is_dir, stable, next_stable) =
            engine.store.columns();
        let (keys, ent, postings) = engine.ngram.parts();
        let (min_len, max_len) = engine.ngram.lens();
        Snapshot {
            min_len: min_len as u32,
            max_len: max_len as u32,
            next_stable,
            roots: roots.to_vec(),
            alive: alive.to_vec(),
            name_off: name_off.to_vec(),
            name_len: name_len.to_vec(),
            parent: parent.to_vec(),
            first_child: first_child.to_vec(),
            next_sibling: next_sibling.to_vec(),
            size: size.to_vec(),
            mtime: mtime.to_vec(),
            is_dir: is_dir.to_vec(),
            stable: stable.to_vec(),
            pool: engine.pool.as_bytes().to_vec(),
            keys: keys.to_vec(),
            ent: ent.to_vec(),
            postings,
        }
    }
}

/// 把副本写成快照文件（`.tmp` + `rename`；不碰引擎，不持锁）。
pub fn write(s: &Snapshot, path: &Path) -> io::Result<u64> {
    let tmp = tmp_path(path);
    if let Some(dir) = tmp.parent() {
        fs::create_dir_all(dir)?;
    }
    {
        let file = File::create(&tmp)?;
        let mut w = HashedWriter::new(BufWriter::with_capacity(1 << 20, file));

        w.bytes(MAGIC)?;
        w.u32(VERSION)?;
        w.u32(s.min_len)?;
        w.u32(s.max_len)?;
        w.u64(s.next_stable)?;
        w.u32(s.alive.len() as u32)?;
        w.u32(s.keys.len() as u32)?;
        w.u32(s.postings.len() as u32)?;
        w.u64(s.pool.len() as u64)?;

        w.u32(s.roots.len() as u32)?;
        for r in &s.roots {
            w.u32(r.len() as u32)?;
            w.bytes(r.as_bytes())?;
        }

        w.bools(&s.alive)?;
        w.u32s(&s.name_off)?;
        w.u32s(&s.name_len)?;
        w.u32s(&s.parent)?;
        w.u32s(&s.first_child)?;
        w.u32s(&s.next_sibling)?;
        w.u64s(&s.size)?;
        w.i64s(&s.mtime)?;
        w.bools(&s.is_dir)?;
        w.u64s(&s.stable)?;

        w.bytes(&s.pool)?;

        w.u64s(&s.keys)?;
        for e in &s.ent {
            w.u32(e.start)?;
            w.u32(e.count)?;
        }
        w.u32s(&s.postings)?;

        let sum = w.finish()?;
        w.into_inner().flush()?;
        // 校验和单独写在文件末尾（不参与自身计算）
        let mut f = fs::OpenOptions::new().append(true).open(&tmp)?;
        f.write_all(&sum.to_le_bytes())?;
        f.flush()?;
    }
    fs::rename(&tmp, path)?;
    Ok(fs::metadata(path).map(|m| m.len()).unwrap_or(0))
}

/// 快照大小（字节），用于日志。
pub fn save(engine: &mut Engine, roots: &[String], path: &Path) -> io::Result<u64> {
    // 增量段先并进基线，快照里只有一份倒排
    engine.ngram.merge_delta();
    let snap = Snapshot::capture(engine, roots);
    write(&snap, path)
}

/// 快照打不开的原因。**调用方必须区分这两类**：
///
/// - `Missing` / `RootsChanged`：属于「可以自动扫盘」——首次部署没有快照只能扫，
///   roots 是用户改的配置，跟着重建符合预期；
/// - `Corrupt`：索引本身坏了（magic/版本/校验和/越界），扫盘会静默抹掉证据并耗时
///   十几秒，按硬规定必须由人执行 `sfsd --rescan`（见 decisions/2026-12.md）。
#[derive(Debug, Clone)]
pub enum LoadError {
    /// 文件不存在：首次部署或快照被人工删掉。
    Missing,
    /// 快照记录的根目录与配置不一致（用户改了 `roots`）。`message` 里带两侧的列表。
    RootsChanged { message: String },
    /// 快照损坏或版本不兼容：不自动重扫。
    Corrupt(String),
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LoadError::Missing => write!(f, "快照文件不存在"),
            LoadError::RootsChanged { message } => write!(f, "{message}"),
            LoadError::Corrupt(why) => write!(f, "{why}"),
        }
    }
}

impl std::error::Error for LoadError {}

/// `load_inner` 用这个前缀把「roots 变了」和「索引坏了」区分开：
/// 内部各步都用 `String` 报错，这里只在边界做一次分类，不为此改十几个 `?`。
const ROOTS_TAG: &str = "roots-changed:";

/// 加载快照。三种失败原因由 [`LoadError`] 区分，见上面的说明。
pub fn load(path: &Path, expect_roots: &[String]) -> Result<Engine, LoadError> {
    if !path.exists() {
        return Err(LoadError::Missing);
    }
    load_inner(path, expect_roots).map_err(|e| match e.strip_prefix(ROOTS_TAG) {
        Some(rest) => LoadError::RootsChanged {
            message: rest.to_string(),
        },
        None => LoadError::Corrupt(e),
    })
}

fn load_inner(path: &Path, expect_roots: &[String]) -> Result<Engine, String> {
    let file = File::open(path).map_err(|e| format!("打开快照失败: {e}"))?;
    let total = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    if total < 16 {
        return Err("快照文件过短".to_string());
    }

    // 先整块读进来校验，再解析（避免解析到一半发现坏数据）
    let mut buf = Vec::with_capacity(total as usize);
    {
        let mut r = BufReader::with_capacity(1 << 20, file);
        r.read_to_end(&mut buf).map_err(|e| format!("读快照失败: {e}"))?;
    }
    if buf.len() < 16 {
        return Err("快照文件过短".to_string());
    }
    let split = buf.len() - 8;
    let want = u64::from_le_bytes(buf[split..].try_into().unwrap());
    if fnv1a(&buf[..split]) != want {
        return Err("快照校验和不匹配（可能写了一半）".to_string());
    }

    let mut r = Cursor { buf: &buf[..split], pos: 0 };
    let magic = r.bytes(8)?;
    if magic != MAGIC {
        return Err("不是索引快照（magic 不匹配）".to_string());
    }
    let version = r.u32()?;
    if version != VERSION && version != 1 {
        return Err(format!("快照版本 {version} 与当前 {VERSION} 不兼容"));
    }
    let min_len = r.u32()? as u8;
    let max_len = r.u32()? as u8;
    let next_stable = r.u64()?;
    let n_nodes = r.u32()? as usize;
    let n_keys = r.u32()? as usize;
    let n_postings = r.u32()? as usize;
    let pool_len = r.u64()? as usize;

    let n_roots = r.u32()? as usize;
    let mut roots = Vec::with_capacity(n_roots);
    for _ in 0..n_roots {
        let l = r.u32()? as usize;
        roots.push(String::from_utf8(r.bytes(l)?.to_vec()).map_err(|_| "根目录不是 UTF-8")?);
    }
    if roots != expect_roots {
        return Err(format!("{ROOTS_TAG}快照的根目录 {roots:?} 与配置 {expect_roots:?} 不一致"));
    }

    let alive = r.bools(n_nodes)?;
    let name_off = r.u32s(n_nodes)?;
    let name_len = r.u32s(n_nodes)?;
    let parent = r.u32s(n_nodes)?;
    let first_child = r.u32s(n_nodes)?;
    let next_sibling = r.u32s(n_nodes)?;
    let size = r.u64s(n_nodes)?;
    let mtime = r.i64s(n_nodes)?;
    let is_dir = r.bools(n_nodes)?;
    let stable = r.u64s(n_nodes)?;

    let pool = NamePool::from_bytes(r.bytes(pool_len)?.to_vec())?;

    let keys = r.u64s(n_keys)?;
    let mut ent = Vec::with_capacity(n_keys);
    for _ in 0..n_keys {
        let start = r.u32()?;
        let count = r.u32()?;
        if (start as usize + count as usize) > n_postings {
            return Err("倒排条目越界".to_string());
        }
        ent.push(Ent { start, count });
    }
    let postings = r.u32s(n_postings)?;

    if version == 1 {
        let legacy_bytes = n_nodes
            .checked_mul(12)
            .ok_or_else(|| "快照节点数过大".to_string())?;
        let trailing = split - r.pos;
        if trailing == legacy_bytes {
            // 49f2b49 之前写出的三份全库排序数组：已废弃，直接跳过。
            r.pos = split;
        } else if trailing != 0 {
            return Err(format!("v1 快照尾部有 {trailing} 字节未解析"));
        }
    }
    if r.pos != split {
        return Err(format!("快照尾部还有 {} 字节未解析", split - r.pos));
    }

    // 结构自检：字段取值必须自洽，否则宁可重扫
    for id in 0..n_nodes {
        if !alive[id] {
            continue;
        }
        if (name_off[id] as usize + name_len[id] as usize) > pool_len {
            return Err(format!("节点 {id} 的名字区间越界"));
        }
        let p = parent[id];
        if p != crate::node::NO_NODE && p as usize >= n_nodes {
            return Err(format!("节点 {id} 的父指针越界"));
        }
    }

    let store = NodeStore::from_columns(
        alive,
        name_off,
        name_len,
        parent,
        first_child,
        next_sibling,
        size,
        mtime,
        is_dir,
        stable,
        next_stable,
    )?;
    let ngram = NgramIndex::from_parts(min_len, max_len, keys, ent, postings);
    // 全库预排数组已废弃，查询只排候选集；加载后保持空表。
    let sort = SortIndexes::default();
    Ok(Engine::from_parts(store, pool, ngram, sort))
}

fn tmp_path(path: &Path) -> std::path::PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(".tmp");
    std::path::PathBuf::from(s)
}

/// FNV-1a 64：比 CRC32 快，够用来发现写一半/被截断。
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x1000_0000_01b3);
    }
    h
}

struct HashedWriter<W: Write> {
    w: W,
    h: u64,
}

impl<W: Write> HashedWriter<W> {
    fn new(w: W) -> Self {
        Self {
            w,
            h: 0xcbf2_9ce4_8422_2325,
        }
    }
    fn mix(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.h ^= b as u64;
            self.h = self.h.wrapping_mul(0x1000_0000_01b3);
        }
    }
    fn bytes(&mut self, b: &[u8]) -> io::Result<()> {
        self.w.write_all(b)?;
        self.mix(b);
        Ok(())
    }
    fn u32(&mut self, v: u32) -> io::Result<()> {
        self.bytes(&v.to_le_bytes())
    }
    fn u64(&mut self, v: u64) -> io::Result<()> {
        self.bytes(&v.to_le_bytes())
    }
    fn i64(&mut self, v: i64) -> io::Result<()> {
        self.bytes(&v.to_le_bytes())
    }
    fn bools(&mut self, v: &[bool]) -> io::Result<()> {
        // 逐段转换太占内存，按 64KB 分块写
        let mut chunk = Vec::with_capacity(65536);
        for &b in v {
            chunk.push(b as u8);
            if chunk.len() == 65536 {
                self.bytes(&chunk)?;
                chunk.clear();
            }
        }
        if !chunk.is_empty() {
            self.bytes(&chunk)?;
        }
        Ok(())
    }
    fn u32s(&mut self, v: &[u32]) -> io::Result<()> {
        let mut chunk = Vec::with_capacity(65536);
        for &x in v {
            chunk.extend_from_slice(&x.to_le_bytes());
            if chunk.len() >= 65536 {
                self.bytes(&chunk)?;
                chunk.clear();
            }
        }
        if !chunk.is_empty() {
            self.bytes(&chunk)?;
        }
        Ok(())
    }
    fn u64s(&mut self, v: &[u64]) -> io::Result<()> {
        let mut chunk = Vec::with_capacity(65536);
        for &x in v {
            chunk.extend_from_slice(&x.to_le_bytes());
            if chunk.len() >= 65536 {
                self.bytes(&chunk)?;
                chunk.clear();
            }
        }
        if !chunk.is_empty() {
            self.bytes(&chunk)?;
        }
        Ok(())
    }
    fn i64s(&mut self, v: &[i64]) -> io::Result<()> {
        let mut chunk = Vec::with_capacity(65536);
        for &x in v {
            chunk.extend_from_slice(&x.to_le_bytes());
            if chunk.len() >= 65536 {
                self.bytes(&chunk)?;
                chunk.clear();
            }
        }
        if !chunk.is_empty() {
            self.bytes(&chunk)?;
        }
        Ok(())
    }
    fn finish(&mut self) -> io::Result<u64> {
        Ok(self.h)
    }
    fn into_inner(self) -> W {
        self.w
    }
}

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn bytes(&mut self, n: usize) -> Result<&'a [u8], String> {
        if self.pos + n > self.buf.len() {
            return Err("快照被截断".to_string());
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }
    fn u32(&mut self) -> Result<u32, String> {
        let b = self.bytes(4)?;
        Ok(u32::from_le_bytes(b.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64, String> {
        let b = self.bytes(8)?;
        Ok(u64::from_le_bytes(b.try_into().unwrap()))
    }
    fn bools(&mut self, n: usize) -> Result<Vec<bool>, String> {
        Ok(self.bytes(n)?.iter().map(|&b| b != 0).collect())
    }
    fn u32s(&mut self, n: usize) -> Result<Vec<u32>, String> {
        let raw = self.bytes(n * 4)?;
        let mut out = Vec::with_capacity(n);
        for c in raw.chunks_exact(4) {
            out.push(u32::from_le_bytes(c.try_into().unwrap()));
        }
        Ok(out)
    }
    fn u64s(&mut self, n: usize) -> Result<Vec<u64>, String> {
        let raw = self.bytes(n * 8)?;
        let mut out = Vec::with_capacity(n);
        for c in raw.chunks_exact(8) {
            out.push(u64::from_le_bytes(c.try_into().unwrap()));
        }
        Ok(out)
    }
    fn i64s(&mut self, n: usize) -> Result<Vec<i64>, String> {
        let raw = self.bytes(n * 8)?;
        let mut out = Vec::with_capacity(n);
        for c in raw.chunks_exact(8) {
            out.push(i64::from_le_bytes(c.try_into().unwrap()));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_snapshot(tag: &str) -> std::path::PathBuf {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "sfs_snapshot_{tag}_{}_{}.bin",
            std::process::id(),
            n
        ))
    }

    #[test]
    fn v2_round_trip_without_sort_arrays() {
        let path = temp_snapshot("roundtrip");
        let roots = vec!["/tmp/sfs-snapshot-test".to_string()];
        let mut engine = Engine::new(16);
        let dir = engine.push_node("docs", 0, 0, 1_700_000_000, true);
        let file = engine.push_node("hello.txt", dir, 12, 1_700_000_100, false);
        engine.finish_build();

        let written = save(&mut engine, &roots, &path).expect("保存快照失败");
        assert!(written > 0);

        let loaded = load(&path, &roots).expect("加载 v2 快照失败");
        assert_eq!(loaded.store.len(), 3);
        assert_eq!(loaded.store.live(), 3);
        assert_eq!(loaded.name_of(file), "hello.txt");
        assert!(loaded.ngram.gram_count() > 0);
        assert!(loaded.sort.by_time.is_empty());
        assert!(loaded.sort.by_name.is_empty());
        assert!(loaded.sort.by_size.is_empty());

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn v1_snapshot_without_sort_arrays_loads() {
        let path = temp_snapshot("v1-empty");
        let roots = vec!["/tmp/sfs-snapshot-test".to_string()];
        let mut engine = Engine::new(16);
        engine.push_node("a.txt", 0, 1, 1, false);
        engine.finish_build();
        save(&mut engine, &roots, &path).expect("保存快照失败");

        // 模拟 49f2b49 之后写出的 v1：尾部没有排序数组，只有版本号是 1。
        let mut bytes = fs::read(&path).unwrap();
        bytes[8..12].copy_from_slice(&1u32.to_le_bytes());
        let split = bytes.len() - 8;
        let sum = fnv1a(&bytes[..split]);
        bytes[split..].copy_from_slice(&sum.to_le_bytes());
        fs::write(&path, &bytes).unwrap();

        let loaded = load(&path, &roots).expect("空数组 v1 快照应可直接加载");
        assert_eq!(loaded.store.len(), 2);
        assert!(loaded.sort.by_time.is_empty());

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn v1_snapshot_with_legacy_sort_arrays_loads() {
        let path = temp_snapshot("v1-legacy");
        let roots = vec!["/tmp/sfs-snapshot-test".to_string()];
        let mut engine = Engine::new(16);
        engine.push_node("a.txt", 0, 1, 1, false);
        engine.finish_build();
        let n = engine.store.len();
        save(&mut engine, &roots, &path).expect("保存快照失败");

        // 模拟 49f2b49 之前写出的 v1：postings 后带三份 u32[n] 排序数组。
        let mut bytes = fs::read(&path).unwrap();
        bytes.truncate(bytes.len() - 8);
        bytes.extend(std::iter::repeat(0u8).take(n * 12));
        bytes[8..12].copy_from_slice(&1u32.to_le_bytes());
        let sum = fnv1a(&bytes);
        bytes.extend_from_slice(&sum.to_le_bytes());
        fs::write(&path, &bytes).unwrap();

        let loaded = load(&path, &roots).expect("带旧排序数组的 v1 快照应可直接加载");
        assert_eq!(loaded.store.len(), n);
        assert!(loaded.sort.by_time.is_empty());

        let _ = fs::remove_file(&path);
    }
}

