//! 搜索结果缓存，对齐 Go 的 `SearchResultCache`（`main/file_index.go:490`）。
//!
//! - key = `kw1|kw2|…|sortBy|sortOrder`（**不含** offset/limit/fileType），
//!   与 `searchCacheKey`（`main/file_index.go:101`）逐字节一致；
//! - TTL 5 分钟（`main/file_index.go:22 CacheTTL`）；
//! - 写路径按节点 id 反查受影响 key 全部删除（`main/file_index.go:411-417`）。
//!
//! 阶段 1 还没有写路径，`invalidate_ids` 先给阶段 2 的 watcher 备着。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub struct Cached {
    /// 目录段（已按排序键排好）
    pub dirs: Vec<u32>,
    /// 文件段（已按排序键排好）
    pub files: Vec<u32>,
    ts: Instant,
}

struct Inner {
    map: HashMap<String, Arc<Cached>>,
    by_id: HashMap<u32, HashSet<String>>,
    last_clean: Instant,
}

pub struct SearchCache {
    ttl: Duration,
    inner: Mutex<Inner>,
    /// 失效代际号：每次 `clear_all`/`invalidate_*` 自增。查询在**读索引之前**取号，
    /// 回填时比对——号变了说明「算的过程中索引变过」，这条结果直接丢掉，不进缓存。
    /// 不做这一步的后果：`计算 < 清空 < 回填` 的交错会让旧结果活满整个 TTL（实测 300s）。
    gen: AtomicU64,
}

impl SearchCache {
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            inner: Mutex::new(Inner {
                map: HashMap::new(),
                by_id: HashMap::new(),
                last_clean: Instant::now(),
            }),
            gen: AtomicU64::new(0),
        }
    }

    /// 缓存规模：(条目数, 估算占用字节)。
    ///
    /// 估算口径：每条 `dirs`/`files` 各 4 字节 + `Vec` 头 + `Arc`/`HashMap` 槽位约 96 字节。
    /// 用来回答「缓存是不是变成了隐性内存上限」——大数据集下最坏情况是
    /// 「关键词条数 × 命中集大小 × 4 字节」。
    pub fn stats(&self) -> (usize, usize) {
        let g = match self.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let mut bytes = 0usize;
        for (k, v) in g.map.iter() {
            bytes += k.len() + 96 + (v.dirs.len() + v.files.len()) * 4;
        }
        (g.map.len(), bytes)
    }

    /// 当前失效代际号。**必须在读索引之前取**：之后任何一次失效都会让它变，
    /// `put` 据此丢弃「算到一半索引被改过」的结果。
    pub fn generation(&self) -> u64 {
        self.gen.load(Ordering::Relaxed)
    }

    /// 与 Go `searchCacheKey` 相同：每个关键词后跟 `|`，再接 `sortBy|sortOrder`。
    pub fn key(keywords: &[String], sort_by: u8, sort_order: u8) -> String {
        let mut s = String::with_capacity(24 + keywords.iter().map(|k| k.len() + 1).sum::<usize>());
        for k in keywords {
            s.push_str(k);
            s.push('|');
        }
        s.push_str(&sort_by.to_string());
        s.push('|');
        s.push_str(&sort_order.to_string());
        s
    }

    pub fn get(&self, key: &str) -> Option<Arc<Cached>> {
        let g = self.inner.lock().ok()?;
        let c = g.map.get(key)?;
        if c.ts.elapsed() < self.ttl {
            Some(Arc::clone(c))
        } else {
            None
        }
    }

    pub fn put(
        &self,
        key: String,
        dirs: Vec<u32>,
        files: Vec<u32>,
        gen: u64,
    ) -> Option<Arc<Cached>> {
        // 代际号变了：这份结果是在「索引已经被改过」之前算的，丢掉不入缓存。
        // 注意比较放在拿锁之前——失效路径是先自增 gen 再拿锁，所以这里看到的值只会更旧。
        if self.gen.load(Ordering::Relaxed) != gen {
            return None;
        }
        let mut g = match self.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        // 顺手清过期项（Go 用 lastClean 节流，这里每 5 分钟清一次）
        if g.last_clean.elapsed() >= self.ttl {
            let ttl = self.ttl;
            let stale: Vec<String> = g
                .map
                .iter()
                .filter(|(_, c)| c.ts.elapsed() >= ttl)
                .map(|(k, _)| k.clone())
                .collect();
            for k in stale {
                if let Some(c) = g.map.remove(&k) {
                    index_remove(&mut g.by_id, &c, &k);
                }
            }
            g.last_clean = Instant::now();
        }

        let cached = Arc::new(Cached {
            dirs,
            files,
            ts: Instant::now(),
        });
        for &id in cached.dirs.iter().chain(cached.files.iter()) {
            g.by_id.entry(id).or_default().insert(key.clone());
        }
        g.map.insert(key, Arc::clone(&cached));
        Some(cached)
    }

    /// 写路径：删掉包含这些 id 的所有缓存项（对齐 Go 的 `InvalidateByIDs`）。
    pub fn invalidate_ids(&self, ids: &[u32]) {
        // 先换代再清：正在算的查询看到旧号，回填时会被丢弃
        self.gen.fetch_add(1, Ordering::Relaxed);
        let mut g = match self.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let mut keys: HashSet<String> = HashSet::new();
        for id in ids {
            if let Some(ks) = g.by_id.remove(id) {
                keys.extend(ks);
            }
        }
        for k in keys {
            g.map.remove(&k);
        }
    }

    pub fn clear_all(&self) {
        // 先换代再清：正在算的查询看到旧号，回填时会被丢弃
        self.gen.fetch_add(1, Ordering::Relaxed);
        let mut g = match self.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        g.map.clear();
        g.by_id.clear();
    }

    /// 写路径：新名字会让「它的子串」类关键词的缓存失效（对齐 Go 的
    /// `InvalidateByNewFile`）。key 形如 `kw1|kw2|sortBy|sortOrder`。
    pub fn invalidate_by_new_file(&self, name: &str) {
        // 先换代再清：正在算的查询看到旧号，回填时会被丢弃
        self.gen.fetch_add(1, Ordering::Relaxed);
        let name = name.to_lowercase();
        let mut g = match self.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let stale: Vec<String> = g
            .map
            .keys()
            .filter(|k| {
                let mut it = k.split('|').rev();
                it.next(); // sortOrder
                it.next(); // sortBy
                it.any(|kw| !kw.is_empty() && name.contains(kw))
            })
            .cloned()
            .collect();
        for k in stale {
            if let Some(c) = g.map.remove(&k) {
                index_remove(&mut g.by_id, &c, &k);
            }
        }
    }
}

fn index_remove(by_id: &mut HashMap<u32, HashSet<String>>, c: &Cached, key: &str) {
    for &id in c.dirs.iter().chain(c.files.iter()) {
        if let Some(ks) = by_id.get_mut(&id) {
            ks.remove(key);
            if ks.is_empty() {
                by_id.remove(&id);
            }
        }
    }
}
