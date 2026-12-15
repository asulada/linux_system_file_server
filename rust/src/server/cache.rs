//! 搜索结果缓存，对齐 Go 的 `SearchResultCache`（`main/file_index.go:490`）。
//!
//! - key = `kw1|kw2|…|sortBy|sortOrder`（**不含** offset/limit/fileType），
//!   与 `searchCacheKey`（`main/file_index.go:101`）逐字节一致；
//! - TTL 5 分钟（`main/file_index.go:22 CacheTTL`）；
//! - 写路径按节点 id 反查受影响 key 全部删除（`main/file_index.go:411-417`）。
//!
//! 阶段 1 还没有写路径，`invalidate_ids` 先给阶段 2 的 watcher 备着。

use std::collections::{HashMap, HashSet};
use std::hash::Hasher;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub struct Cached {
    /// 目录段（已按排序键排好）
    pub dirs: Vec<u32>,
    /// 文件段（已按排序键排好）
    pub files: Vec<u32>,
    ts: Instant,
    /// 写入时的失效代际号：get 只认当前代，旧代当未命中（写路径只自增 gen，不拿锁）
    gen: u64,
}

struct Inner {
    map: HashMap<String, Arc<Cached>>,
    /// id → 收录它的缓存键的**哈希**（不是 String 键名）：`put` 要对整份结果
    /// （比如 `txt` 的 3 万条）逐个 id 登记一次，存 String 就得每条 clone 一次
    /// 堆分配（实测持锁 ~5ms），存 u64 只插一个数字（~0.2ms）。
    /// 碰撞概率 2^-64；`invalidate_ids` 删条目时按 `map` 里真 key 的哈希再核对。
    by_id: HashMap<u32, HashSet<u64>>,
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
        // 旧代条目当未命中：写路径只自增 `gen`（不拿这把锁），物理清理在 `put` 里顺手做
        if c.gen == self.gen.load(Ordering::Relaxed) && c.ts.elapsed() < self.ttl {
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
        // 顺手清过期项（Go 用 lastClean 节流，这里每 5 分钟清一次），以及旧代条目
        let cur = self.gen.load(Ordering::Relaxed);
        let need_sweep = g.last_clean.elapsed() >= self.ttl || g.map.iter().any(|(_, c)| c.gen != cur);
        if need_sweep {
            let ttl = self.ttl;
            let stale: Vec<String> = g
                .map
                .iter()
                .filter(|(_, c)| c.gen != cur || c.ts.elapsed() >= ttl)
                .map(|(k, _)| k.clone())
                .collect();
            for k in stale {
                if let Some(c) = g.map.remove(&k) {
                    let kh = hash_key(&k);
                    index_remove(&mut g.by_id, &c, kh);
                }
            }
            g.last_clean = Instant::now();
        }

        let cached = Arc::new(Cached {
            dirs,
            files,
            ts: Instant::now(),
            gen,
        });
        let kh = hash_key(&key);
        for &id in cached.dirs.iter().chain(cached.files.iter()) {
            g.by_id.entry(id).or_default().insert(kh);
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
        let mut hashes: HashSet<u64> = HashSet::new();
        for id in ids {
            if let Some(hs) = g.by_id.remove(id) {
                hashes.extend(hs);
            }
        }
        if hashes.is_empty() {
            return;
        }
        // 按 map 里真 key 的哈希匹配（哈希碰撞只剩理论上的 2^-64）
        let mut hit_hashes: HashSet<u64> = HashSet::new();
        g.map.retain(|k, _| {
            let kh = hash_key(k);
            if hashes.contains(&kh) {
                hit_hashes.insert(kh);
                false
            } else {
                true
            }
        });
        // 其它 id 的 by_id 里还挂着这些已删键的哈希，顺手摘掉防泄漏
        if !hit_hashes.is_empty() {
            g.by_id.retain(|_, hs| {
                hs.retain(|h| !hit_hashes.contains(h));
                !hs.is_empty()
            });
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
    pub fn invalidate_by_new_file(&self, _name: &str) {
        // 只换代、不拿锁：条目在 `get`/`put` 里按代际比对，旧代直接当未命中。
        // 压测实测原实现（持锁逐 key 做 `name.contains(kw)`）在 207k 档 churn 下
        // 180µs/事件，几乎全是与 8 个查询线程抢这把锁的时间；语义只放宽到「多失效」，
        // 不会让旧结果活下来。
        self.gen.fetch_add(1, Ordering::Relaxed);
    }
}

/// 缓存键的 64 位哈希（FxHash，与倒排同一套；键来自本进程拼的字符串，非敌对输入）。
fn hash_key(s: &str) -> u64 {
    let mut h = crate::ngram::FxHasher::default();
    h.write(s.as_bytes());
    h.finish()
}

fn index_remove(by_id: &mut HashMap<u32, HashSet<u64>>, c: &Cached, kh: u64) {
    for &id in c.dirs.iter().chain(c.files.iter()) {
        if let Some(ks) = by_id.get_mut(&id) {
            ks.remove(&kh);
            if ks.is_empty() {
                by_id.remove(&id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kws(w: &str) -> Vec<String> {
        vec![w.to_string()]
    }

    /// `invalidate_ids` 只删含该 id 的缓存项；无关项保留，其余 id 的 by_id 不留已删键的哈希。
    #[test]
    fn invalidate_ids_removes_affected_and_cleans_index() {
        let c = SearchCache::new(Duration::from_secs(300));
        let g = c.generation();
        let k1 = SearchCache::key(&kws("报表"), 0, 0);
        let k2 = SearchCache::key(&kws("合同"), 0, 0);
        let k3 = SearchCache::key(&kws("台账"), 0, 0);
        c.put(k1.clone(), vec![1], vec![10, 11], g).unwrap();
        c.put(k2.clone(), vec![2], vec![10], g).unwrap();
        c.put(k3.clone(), vec![3], vec![30], g).unwrap();
        assert!(c.get(&k1).is_some());

        c.invalidate_ids(&[10]);

        let inner = c.inner.lock().unwrap();
        assert!(!inner.map.contains_key(&k1));
        assert!(!inner.map.contains_key(&k2));
        // 无关项留在 map 里（get 仍因换代返回 None），by_id 映射完好
        assert!(inner.map.contains_key(&k3));
        for id in [1u32, 2, 10, 11] {
            assert!(!inner.by_id.contains_key(&id), "id {id} 仍挂着已删键");
        }
        assert_eq!(inner.by_id.get(&30).map(|s| s.len()), Some(1));
        assert_eq!(inner.by_id.get(&3).map(|s| s.len()), Some(1));
    }

    /// 旧代际号的结果不入缓存；clear_all 后旧条目与 by_id 一并清空。
    #[test]
    fn stale_generation_and_clear_all() {
        let c = SearchCache::new(Duration::from_secs(300));
        let g = c.generation();
        let k = SearchCache::key(&kws("报表"), 0, 0);
        c.put(k.clone(), vec![1], vec![10], g).unwrap();
        c.invalidate_ids(&[99]); // 换代但不命中任何缓存项
        assert!(c.put(SearchCache::key(&kws("合同"), 0, 0), vec![2], vec![20], g).is_none());
        c.clear_all();
        assert!(c.get(&k).is_none());
        let inner = c.inner.lock().unwrap();
        assert!(inner.map.is_empty());
        assert!(inner.by_id.is_empty());
    }

    /// by_id 里只剩数字哈希；同一 id 多个键、同一键被覆盖都只留一份哈希。
    #[test]
    fn put_by_id_holds_hashes_only() {
        let c = SearchCache::new(Duration::from_secs(300));
        let g = c.generation();
        let k1 = SearchCache::key(&kws("报表"), 0, 0);
        let k2 = SearchCache::key(&kws("合同"), 0, 0);
        c.put(k1.clone(), vec![1], vec![10], g).unwrap();
        c.put(k2, vec![1], vec![10], g).unwrap();
        c.put(k1, vec![1], vec![10], g).unwrap();
        let inner = c.inner.lock().unwrap();
        let hs = inner.by_id.get(&10).unwrap();
        assert_eq!(hs.len(), 2);
        assert!(hs.contains(&hash_key(&SearchCache::key(&kws("报表"), 0, 0))));
        assert!(hs.contains(&hash_key(&SearchCache::key(&kws("合同"), 0, 0))));
    }
}
