//! 字词倒排：gram → 递增 id 列表。
//!
//! 内存模型（M3 版）：
//!   - 基线：紧凑数组 CSR —— `keys`（每个 gram 的 64 位哈希，升序）+ `ent`
//!     （每个 gram 一个 8B 表项：起点/个数）+ `postings`（所有 id 拼在一起，
//!     每个 gram 一段、升序）。一个 5.3M gram / 6000 万 id 的倒排是
//!     `42MB + 42MB + 240MB ≈ 324MB`。
//!   - 增量：`FxMap<u64, Vec<u32>>`，**只追加不删**（删靠结构层 alive 位过滤）。
//!   - 建库：两遍扫描直构 CSR（`build_bulk`）——第一遍只计数，第二遍按算好的
//!     位置顺序回填；中间不需要为每个 gram 分配一个 `Vec`，峰值只有最终结构
//!     + 一张计数表。
//!   - 查询：两段各自升序，双指针归并求交，不物化中间结果；关键词 gram 一次
//!     哈希即可命中，**不分配**（调用方给缓冲）。
//!
//! 为什么是哈希键而不是字节键：字节键要么存 arena 再二分（多 60MB + 每步
//! 字节比较），要么每个键一次 `Box<[u8]>` 分配（530 万次）。64 位哈希把键压成
//! 8 字节、比较变成一次 `u64` 比较，代价是理论上可能碰撞：530 万键落到 2^64
//! 空间的碰撞概率约 8e-7（生日问题），Go 侧同样用 64 位哈希，接受同一风险。

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

/// 短字节键的快速哈希（FxHash 变体）：比默认 SipHash 快 2–3 倍。
///
/// 建库热路径是 6000 万次「算一条 1–30 字节 gram 的哈希」。倒排的键来自文件名，
/// 不是敌对输入，不存在 HashDoS 顾虑。
#[derive(Default)]
pub struct FxHasher(u64);

const FX_SEED: u64 = 0x51_7c_c1_b7_27_22_0a_95;

impl FxHasher {
    #[inline]
    fn add(&mut self, w: u64) {
        self.0 = (self.0.rotate_left(5) ^ w).wrapping_mul(FX_SEED);
    }
}

impl Hasher for FxHasher {
    fn write(&mut self, bytes: &[u8]) {
        let mut chunks = bytes.chunks_exact(8);
        for c in &mut chunks {
            let mut buf = [0u8; 8];
            buf.copy_from_slice(c);
            self.add(u64::from_le_bytes(buf));
        }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            let mut buf = [0u8; 8];
            buf[..rem.len()].copy_from_slice(rem);
            self.add(u64::from_le_bytes(buf) ^ (rem.len() as u64));
        }
        // 长度参与混合：避免 "ab" 与 "ab\0" 之类撞车
        self.add(bytes.len() as u64);
    }
    fn finish(&self) -> u64 {
        self.0
    }
}

type FxMap<K, V> = HashMap<K, V, BuildHasherDefault<FxHasher>>;

/// 一条 gram 的键：64 位哈希（已折叠 ASCII 小写后再算）。
#[inline]
pub fn gram_hash(bytes: &[u8]) -> u64 {
    let mut h = FxHasher::default();
    h.write(bytes);
    h.finish()
}

#[derive(Clone, Copy, Debug)]
pub struct Ent {
    /// 该 gram 的**首块号**（块表下标）；`count == 0` 时为 0。
    pub start: u32,
    /// 该 gram 的 id 条数。
    pub count: u32,
}

/// 块大小：一块内的 id 共享一个起始值和一个字节宽度。
pub const BLK: usize = 64;

thread_local! {
    /// 解码复用缓冲：把打包块还原成 u32 用，稳态零分配。
    static DEC: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) };
}

/// 查询期复用缓冲（线程本地）。所有字段都在 `clear()` 后保留容量，
/// 稳态下每次查询**零分配**。
#[derive(Default)]
pub struct GramScratch {
    /// ASCII 折叠后的字节（长度与原文一致）
    folded: Vec<u8>,
    /// 含非 ASCII 时 `to_lowercase()` 的结果
    other: String,
    ranges: Vec<(u32, u32)>,
    /// 上一次 `keyword_hashes` 用的是哪条路径
    ascii: bool,
}

impl GramScratch {
    pub fn new() -> Self {
        GramScratch::default()
    }

    /// 上一次 `keyword_hashes` 里折叠后的小写字节（校验用）。
    pub fn lowered(&self) -> &[u8] {
        if self.ascii {
            &self.folded
        } else {
            self.other.as_bytes()
        }
    }
}

pub struct NgramIndex {
    min_len: u8,
    max_len: u8,
    keys: Vec<u64>,
    ent: Vec<Ent>,
    /// 打包后的 id 字节流：每块内是「id - 块首」的差值，宽度 1/2/4 字节。
    data: Vec<u8>,
    /// 每块在 `data` 里的字节偏移。
    blk_off: Vec<u32>,
    /// 每块的起始 id（块内第一个 id）。
    blk_base: Vec<u32>,
    /// 每块的差值宽度（字节）。
    blk_w: Vec<u8>,
    /// 建库/合并期间的平铺区；打包完立刻清空，稳态不占内存。
    flat: Vec<u32>,
    delta: FxMap<u64, Vec<u32>>,
    base_ids: u32,
    delta_ids: u32,
    /// 上次合并/建库/加载时的存活文件数：自动合并阈值按它翻倍算
    files_at_merge: u32,
}

impl NgramIndex {
    pub fn new(min_len: usize, max_len: usize) -> Self {
        NgramIndex {
            min_len: min_len.max(1) as u8,
            max_len: max_len.max(1).min(64) as u8,
            keys: Vec::new(),
            ent: Vec::new(),
            data: Vec::new(),
            blk_off: Vec::new(),
            blk_base: Vec::new(),
            blk_w: Vec::new(),
            flat: Vec::new(),
            delta: FxMap::default(),
            base_ids: 0,
            delta_ids: 0,
            files_at_merge: 0,
        }
    }

    // ---------- 打包 / 解码 ----------

    /// 把平铺区按 `ent[i].count` 切成 64 条一块，写成块内 delta 字节流。
    ///
    /// 宽度按块内最大差值定：< 256 → 1 字节，< 65536 → 2 字节，否则 4 字节。
    /// 长 gram（id 密集）自然落 1 字节，短 gram（几条但跨度大）落 4 字节但条数少。
    /// `flat[i]` 必须是升序、且 `ent[i].count` 之和等于 `flat.len()`。
    fn pack(&mut self, flat: &[u32]) {
        self.data.clear();
        self.blk_off.clear();
        self.blk_base.clear();
        self.blk_w.clear();
        let mut off = 0usize;
        let mut p = 0usize;
        for i in 0..self.ent.len() {
            let cnt = self.ent[i].count as usize;
            self.ent[i].start = self.blk_off.len() as u32;
            let mut a = 0usize;
            while a < cnt {
                let b = (cnt - a).min(BLK);
                let base = flat[p + a];
                let last = flat[p + a + b - 1];
                let maxd = last.wrapping_sub(base);
                let w: u8 = if maxd < 256 {
                    1
                } else if maxd < 65536 {
                    2
                } else {
                    4
                };
                self.blk_off.push(off as u32);
                self.blk_base.push(base);
                self.blk_w.push(w);
                self.data.reserve(b * w as usize);
                for k in 0..b {
                    let d = flat[p + a + k] - base;
                    match w {
                        1 => self.data.push(d as u8),
                        2 => self.data.extend_from_slice(&(d as u16).to_le_bytes()),
                        _ => self.data.extend_from_slice(&d.to_le_bytes()),
                    }
                }
                off += b * w as usize;
                a += b;
            }
            p += cnt;
        }
    }

    /// 取平铺区（建库/合并结束前）并打包，然后释放平铺区。
    fn pack_flat(&mut self) {
        let flat = std::mem::take(&mut self.flat);
        self.pack(&flat);
    }

    /// 把第 `i` 个 gram 的全部 id 解码进 `out`（先清空，保留容量）。
    fn decode_into(&self, i: usize, out: &mut Vec<u32>) {
        out.clear();
        let cnt = self.ent[i].count as usize;
        if cnt == 0 {
            return;
        }
        out.reserve(cnt);
        let mut done = 0usize;
        let mut blk = self.ent[i].start as usize;
        while done < cnt {
            let b = (cnt - done).min(BLK);
            let base = self.blk_base[blk];
            let w = self.blk_w[blk] as usize;
            let o = self.blk_off[blk] as usize;
            match w {
                1 => {
                    for k in 0..b {
                        out.push(base + self.data[o + k] as u32);
                    }
                }
                2 => {
                    for k in 0..b {
                        let d = u16::from_le_bytes([self.data[o + 2 * k], self.data[o + 2 * k + 1]]);
                        out.push(base + d as u32);
                    }
                }
                _ => {
                    for k in 0..b {
                        let j = o + 4 * k;
                        let d = u32::from_le_bytes([
                            self.data[j],
                            self.data[j + 1],
                            self.data[j + 2],
                            self.data[j + 3],
                        ]);
                        out.push(base.wrapping_add(d));
                    }
                }
            }
            done += b;
            blk += 1;
        }
    }

    // ---------- 切词 ----------

    /// 与 Go 侧对齐的 gram 切分（`main/file_index.go:36-52` `generateNgrams`）：
    /// 先小写（由调用方做）、按非字母数字分块、每块内按**字符**取窗口
    /// `min_len..=max_len`（Go 是 `MinGram=1`、`MaxGram=10`）。
    ///
    /// 窗口打的是**字符**边界，所以中文一字 3 字节也不会被撕开；
    /// 返回的区间是折叠后缓冲里的字节范围（折叠是 1:1，偏移不变）。
    fn windows_into(&self, s: &str, out: &mut Vec<(u32, u32)>) {
        out.clear();
        let min_len = self.min_len as usize;
        let max_len = self.max_len as usize;
        let mut starts: Vec<u32> = Vec::with_capacity(16);
        for (bi, ch) in s.char_indices() {
            if ch.is_alphanumeric() {
                starts.push(bi as u32);
                continue;
            }
            push_windows(&starts, bi as u32, min_len, max_len, out);
            starts.clear();
        }
        push_windows(&starts, s.len() as u32, min_len, max_len, out);
    }

    /// 把一条名字折成小写（只折 ASCII A–Z，长度不变）写进 `folded`。
    #[inline]
    fn fold_into(src: &str, folded: &mut Vec<u8>) {
        folded.clear();
        folded.reserve(src.len());
        for &b in src.as_bytes() {
            folded.push(if b.is_ascii_uppercase() { b + 32 } else { b });
        }
    }

    /// 一条名字的全部 gram 哈希（**不去重**，建库期用；去重交给回填时的相邻判重）。
    fn hashes_of(&self, name: &str, sc: &mut GramScratch, out: &mut Vec<u64>) {
        out.clear();
        let GramScratch {
            folded, ranges, ..
        } = sc;
        Self::fold_into(name, folded);
        self.windows_into(name, ranges);
        for &(sb, eb) in ranges.iter() {
            out.push(gram_hash(&folded[sb as usize..eb as usize]));
        }
    }

    /// 一条关键词的 gram 哈希（升序、去重）。
    ///
    /// 关键词先折叠成小写：ASCII 走原地折叠（零分配）；含非 ASCII 时用
    /// `to_lowercase()`（与 Go 的 `strings.ToLower` 对齐，这类关键词很少）。
    pub fn keyword_hashes(&self, kw: &str, sc: &mut GramScratch, out: &mut Vec<u64>) {
        out.clear();
        let ascii = kw.is_ascii();
        let GramScratch {
            folded,
            other,
            ranges,
            ascii: flag,
        } = sc;
        *flag = ascii;
        let src: &str = if ascii {
            Self::fold_into(kw, folded);
            // 折叠是 1:1 的 ASCII 变换，缓冲一定是合法 UTF-8
            std::str::from_utf8(folded).unwrap()
        } else {
            other.clear();
            other.push_str(&kw.to_lowercase());
            other.as_str()
        };
        let mut starts: Vec<u32> = Vec::with_capacity(16);
        let min_len = self.min_len as usize;
        let max_len = self.max_len as usize;
        ranges.clear();
        for (bi, ch) in src.char_indices() {
            if ch.is_alphanumeric() {
                starts.push(bi as u32);
                continue;
            }
            push_windows(&starts, bi as u32, min_len, max_len, ranges);
            starts.clear();
        }
        push_windows(&starts, src.len() as u32, min_len, max_len, ranges);
        let bytes = src.as_bytes();
        for &(sb, eb) in ranges.iter() {
            out.push(gram_hash(&bytes[sb as usize..eb as usize]));
        }
        out.sort_unstable();
        out.dedup();
    }

    /// 关键词本身是否正好是一条 gram（无分隔符、字符数落在窗口内）。
    ///
    /// 是的话，倒排里「含有该 gram」等价于「含有该子串」——**不需要再做 contains 校验**，
    /// 求交结果就是精确集合。这是查询热路径的关键：否则每条候选都要扫一遍名字。
    pub fn keyword_is_gram(&self, kw: &str) -> bool {
        let mut n = 0usize;
        for c in kw.chars() {
            if !c.is_alphanumeric() {
                return false;
            }
            n += 1;
        }
        n >= self.min_len as usize && n <= self.max_len as usize
    }

    // ---------- 建库 ----------

    /// 两遍扫描直构 CSR：调用方保证 `name_of(id)` 对 `0..n` 稳定可重复。
    ///
    /// 第一遍只把每个 gram 的出现次数记进一张 `FxMap<u64, u32>`；第二遍按
    /// 前缀和算好的位置顺序回填。相比「每 gram 一个 `Vec` 再整体折叠」：
    /// - 不分配 530 万个 `Vec`（省 127MB 表头 + 约 95MB 容量浪费）；
    /// - 不在折叠时排序 530 万个键、不重写两遍 id；
    /// - 峰值 = 最终结构（324MB）+ 一张计数表（~110MB），不再「新旧两套并存」。
    ///
    /// 代价：每个 gram 哈希两次（计数 + 回填），60M → 120M 次。
    pub fn build_bulk<'a, F>(&mut self, n: u32, name_of: F)
    where
        F: Fn(u32) -> &'a str,
    {
        let mut sc = GramScratch::new();
        let mut hs: Vec<u64> = Vec::with_capacity(64);

        // ---- 第一遍：计数（按出现次数算上界，重复的 gram 留到回填时判重）----
        let mut counts: FxMap<u64, u32> = FxMap::default();
        for id in 0..n {
            self.hashes_of(name_of(id), &mut sc, &mut hs);
            for &h in hs.iter() {
                *counts.entry(h).or_insert(0) += 1;
            }
        }

        // ---- 排序 + 前缀和：一次把最终布局算准 ----
        let mut kv: Vec<(u64, u32)> = counts.drain().collect();
        drop(counts);
        kv.sort_unstable_by_key(|x| x.0);
        let total: usize = kv.iter().map(|x| x.1 as usize).sum();

        self.keys = Vec::with_capacity(kv.len());
        self.ent = Vec::with_capacity(kv.len());
        self.flat = vec![0u32; total];
        let mut cursor: Vec<u32> = Vec::with_capacity(kv.len());
        let mut at: u32 = 0;
        let mut idx: FxMap<u64, u32> = FxMap::default();
        idx.reserve(kv.len());
        for (i, &(h, c)) in kv.iter().enumerate() {
            self.keys.push(h);
            self.ent.push(Ent { start: at, count: c });
            cursor.push(at);
            idx.insert(h, i as u32);
            at = at.wrapping_add(c);
        }
        debug_assert_eq!(at as usize, total);
        drop(kv);

        // ---- 第二遍：按位置回填（同名字里重复的 gram 用 last 判重，O(1)）----
        let mut last: Vec<u32> = vec![u32::MAX; self.ent.len()];
        for id in 0..n {
            self.hashes_of(name_of(id), &mut sc, &mut hs);
            for &h in hs.iter() {
                let i = match idx.get(&h) {
                    Some(&i) => i as usize,
                    None => continue,
                };
                if last[i] == id {
                    continue;
                }
                last[i] = id;
                let c = cursor[i] as usize;
                self.flat[c] = id;
                cursor[i] = (c + 1) as u32;
            }
        }
        drop(last);

        // ---- 第三遍：压掉块尾的空槽（重复 gram 造成），块内仍升序 ----
        let mut wp: usize = 0;
        for i in 0..self.ent.len() {
            let start = self.ent[i].start as usize;
            let written = cursor[i] as usize - start;
            if wp != start {
                self.flat.copy_within(start..start + written, wp);
            }
            self.ent[i].start = wp as u32;
            self.ent[i].count = written as u32;
            wp += written;
        }
        self.flat.truncate(wp);

        // ---- 第四遍：按 64 条一块打包成字节流，随即释放平铺区 ----
        self.pack_flat();

        self.base_ids = wp as u32;
        self.delta_ids = 0;
        self.delta.clear();
        self.delta.shrink_to(0);
    }

    // ---------- 在线增量 ----------

    /// 把一条名字的所有 gram 追加到增量层（id 升序；乱序时该 gram 段就地重排）。
    pub fn add(&mut self, name: &str, id: u32) {
        let mut sc = GramScratch::new();
        let GramScratch {
            folded, ranges, ..
        } = &mut sc;
        Self::fold_into(name, folded);
        self.windows_into(name, ranges);
        // 同一个名字里重复的 gram 只记一次，否则增量段会出现重复 id
        let mut hs: Vec<u64> = ranges
            .iter()
            .map(|&(sb, eb)| gram_hash(&folded[sb as usize..eb as usize]))
            .collect();
        hs.sort_unstable();
        hs.dedup();
        for h in hs {
            match self.delta.get_mut(&h) {
                Some(v) => {
                    let need_sort = v.last().map_or(false, |&last| last > id);
                    v.push(id);
                    if need_sort {
                        v.sort_unstable();
                    }
                }
                None => {
                    self.delta.insert(h, vec![id]);
                }
            }
        }
        self.delta_ids += 1;
    }

    /// 增量层是否该并回基线。`at` 由调用方算（`max(存活数 × 2, 配置下限)`），
    /// 这里只比数字——常量写在本模块里会跟语料规模脱钩。
    pub fn needs_compact(&self, at: u32) -> bool {
        at > 0 && self.delta_ids > at
    }

    /// 把增量并进基线（一次顺序重写，O(总数)）。
    pub fn compact(&mut self) {
        if self.delta.is_empty() {
            return;
        }
        let mut d: Vec<(u64, Vec<u32>)> = self.delta.drain().collect();
        d.sort_unstable_by_key(|x| x.0);

        let total: usize = self.base_ids as usize + d.iter().map(|x| x.1.len()).sum::<usize>();
        let mut keys: Vec<u64> = Vec::with_capacity(self.keys.len() + d.len());
        let mut ent: Vec<Ent> = Vec::with_capacity(self.keys.len() + d.len());
        let mut post: Vec<u32> = Vec::with_capacity(total);
        let mut buf: Vec<u32> = Vec::new();

        let (mut i, mut j) = (0usize, 0usize);
        while i < self.keys.len() || j < d.len() {
            let take_delta = match (i < self.keys.len(), j < d.len()) {
                (true, true) => self.keys[i] > d[j].0,
                (true, false) => false,
                (false, true) => true,
                (false, false) => break,
            };
            let start = post.len() as u32;
            if take_delta {
                keys.push(d[j].0);
                merge_two(&[], &d[j].1, &mut post);
                j += 1;
            } else if j < d.len() && self.keys[i] == d[j].0 {
                keys.push(self.keys[i]);
                self.decode_into(i, &mut buf);
                merge_two(&buf, &d[j].1, &mut post);
                i += 1;
                j += 1;
            } else {
                keys.push(self.keys[i]);
                self.decode_into(i, &mut buf);
                merge_two(&buf, &[], &mut post);
                i += 1;
            }
            ent.push(Ent {
                start,
                count: post.len() as u32 - start,
            });
        }

        self.keys = keys;
        self.ent = ent;
        self.flat = post;
        self.keys = keys;
        self.ent = ent;
        self.flat = post;
        self.pack_flat();
        self.base_ids = self.base_ids_from_ent();
        self.delta_ids = 0;
        self.delta.clear();
        self.delta.shrink_to(0);
    }

    /// 基线段 id 总数（= 各 gram `count` 之和）。
    fn base_ids_from_ent(&self) -> u32 {
        self.ent.iter().map(|e| e.count).sum()
    }

    /// 按 id 重映射表重写倒排（`map[旧id] = 新id`，墓碑写 `NO_NODE`）。
    ///
    /// 只做搬运，不碰磁盘：所有条目顺序保持升序（映射单调），空的 gram 整条丢掉。
    /// 用于结构层 `compact()` 之后让倒排跟新 id 对齐。
    /// 在**只读借用**下构造一份重映射后的副本（锁外做重活，锁内只换指针）。
    ///
    /// 与 `remap` 的区别：不动 `self`，内存峰值翻倍（新旧两份倒排同时在）。
    pub fn remapped(&self, map: &[u32]) -> NgramIndex {
        let mut keys: Vec<u64> = Vec::with_capacity(self.keys.len());
        let mut ent: Vec<Ent> = Vec::with_capacity(self.ent.len());
        let mut post: Vec<u32> = Vec::with_capacity(self.base_ids as usize);
        let mut buf: Vec<u32> = Vec::new();
        for (i, &k) in self.keys.iter().enumerate() {
            let start = post.len() as u32;
            self.decode_into(i, &mut buf);
            for &id in buf.iter() {
                let nid = map.get(id as usize).copied().unwrap_or(crate::node::NO_NODE);
                if nid != crate::node::NO_NODE {
                    post.push(nid);
                }
            }
            let count = post.len() as u32 - start;
            if count > 0 {
                keys.push(k);
                ent.push(Ent { start, count });
            }
        }
        let mut delta: FxMap<u64, Vec<u32>> = FxMap::default();
        let mut delta_ids = 0u32;
        for (k, v) in self.delta.iter() {
            let mut w: Vec<u32> = Vec::with_capacity(v.len());
            for &id in v {
                let nid = map.get(id as usize).copied().unwrap_or(crate::node::NO_NODE);
                if nid != crate::node::NO_NODE {
                    w.push(nid);
                }
            }
            if !w.is_empty() {
                delta_ids += w.len() as u32;
                delta.insert(*k, w);
            }
        }
        let base_ids = post.len() as u32;
        let mut idx = NgramIndex {
            min_len: self.min_len,
            max_len: self.max_len,
            keys,
            ent,
            data: Vec::new(),
            blk_off: Vec::new(),
            blk_base: Vec::new(),
            blk_w: Vec::new(),
            flat: post,
            delta,
            base_ids,
            delta_ids,
            files_at_merge: 0,
        };
        idx.pack_flat();
        idx.base_ids = idx.base_ids_from_ent();
        idx
    }

    pub fn remap(&mut self, map: &[u32]) {
        let mut keys: Vec<u64> = Vec::with_capacity(self.keys.len());
        let mut ent: Vec<Ent> = Vec::with_capacity(self.ent.len());
        let mut post: Vec<u32> = Vec::with_capacity(self.base_ids as usize);
        let mut buf: Vec<u32> = Vec::new();
        for (i, &k) in self.keys.iter().enumerate() {
            let start = post.len() as u32;
            self.decode_into(i, &mut buf);
            for &id in buf.iter() {
                let nid = map.get(id as usize).copied().unwrap_or(crate::node::NO_NODE);
                if nid != crate::node::NO_NODE {
                    post.push(nid);
                }
            }
            let count = post.len() as u32 - start;
            if count > 0 {
                keys.push(k);
                ent.push(Ent { start, count });
            }
        }
        self.keys = keys;
        self.ent = ent;
        self.flat = post;
        self.pack_flat();
        self.base_ids = self.base_ids_from_ent();

        // 增量段同样重映射，空的键直接丢
        let mut delta_ids = 0u32;
        self.delta.retain(|_, v| {
            let mut w = 0usize;
            for i in 0..v.len() {
                let nid = map.get(v[i] as usize).copied().unwrap_or(crate::node::NO_NODE);
                if nid != crate::node::NO_NODE {
                    v[w] = nid;
                    w += 1;
                }
            }
            v.truncate(w);
            delta_ids += w as u32;
            w > 0
        });
        self.delta_ids = delta_ids;
    }

    // ---------- 查询（零分配）----------
    #[inline]
    fn find_hash(&self, h: u64) -> Option<usize> {
        self.keys.binary_search(&h).ok()
    }

    /// 一个 gram 的 id 数（基线段 + 增量段之和；两段可能重复时是上界）。
    pub fn count_hash(&self, h: u64) -> u32 {
        let mut n = 0u32;
        if let Some(i) = self.find_hash(h) {
            n += self.ent[i].count;
        }
        if let Some(d) = self.delta.get(&h) {
            n += d.len() as u32;
        }
        n
    }

    /// 把一个 gram 的全部 id 按升序写入 `out`（先清空，保留容量）。
    pub fn fill_hash(&self, out: &mut Vec<u32>, h: u64) {
        out.clear();
        if let Some(i) = self.find_hash(h) {
            DEC.with(|d| {
                let mut buf = d.borrow_mut();
                self.decode_into(i, &mut *buf);
                out.extend_from_slice(&buf[..]);
            });
        }
        if let Some(d) = self.delta.get(&h) {
            if out.is_empty() {
                out.extend_from_slice(d);
            } else {
                let mut merged: Vec<u32> = Vec::with_capacity(out.len() + d.len());
                merge_two(out, d, &mut merged);
                *out = merged;
            }
        }
    }

    /// 就地把 `cur` 跟一个 gram 的 id 列表求交，返回交后长度。
    pub fn intersect_hash(&self, cur: &mut Vec<u32>, h: u64) -> u32 {
        let mut n = 0;
        if let Some(i) = self.find_hash(h) {
            DEC.with(|d| {
                let mut buf = d.borrow_mut();
                self.decode_into(i, &mut *buf);
                n += intersect_sorted(cur, &buf[..]);
            });
            if cur.is_empty() {
                return 0;
            }
        }
        if let Some(d) = self.delta.get(&h) {
            n += intersect_sorted(cur, d);
        }
        n
    }

    pub fn gram_count(&self) -> usize {
        self.ent.len()
    }

    pub fn posting_len(&self) -> usize {
        self.base_ids as usize
    }

    pub fn base_ids(&self) -> u32 {
        self.base_ids
    }

    pub fn delta_ids(&self) -> u32 {
        self.delta_ids
    }

    /// 上次合并（或建库/加载）时的存活文件数；自动合并阈值 = max(它 × 2, 配置下限)。
    pub fn files_at_merge(&self) -> u32 {
        self.files_at_merge
    }

    pub fn set_files_at_merge(&mut self, n: u32) {
        self.files_at_merge = n;
    }

    pub fn footprint(&self) -> usize {
        self.keys.len() * 8
            + self.ent.len() * std::mem::size_of::<Ent>()
            + self.data.len()
            + self.blk_off.len() * 4
            + self.blk_base.len() * 4
            + self.blk_w.len()
    }

    // ---------- 快照存取 ----------

    /// 快照用的三段原始数据：`keys` 升序、`ent[i].count` 是该 gram 的 id 数、
    /// 第三段是**解码后的平铺 id**（快照格式仍是 u32 平铺，便于与旧档互读）。
    pub fn parts(&self) -> (&[u64], &[Ent], Vec<u32>) {
        let mut flat: Vec<u32> = Vec::with_capacity(self.base_ids as usize);
        for i in 0..self.ent.len() {
            let mut buf = Vec::new();
            self.decode_into(i, &mut buf);
            flat.extend_from_slice(&buf);
        }
        (&self.keys, &self.ent, flat)
    }

    pub fn lens(&self) -> (u8, u8) {
        (self.min_len, self.max_len)
    }

    /// 从快照恢复（增量段为空）。`ent[i].start` 忽略，按 `count` 之和重算并打包。
    pub fn from_parts(
        min_len: u8,
        max_len: u8,
        keys: Vec<u64>,
        mut ent: Vec<Ent>,
        postings: Vec<u32>,
    ) -> Self {
        let base_ids = postings.len() as u32;
        let mut at = 0usize;
        for e in ent.iter_mut() {
            e.start = at as u32;
            at += e.count as usize;
        }
        let mut idx = NgramIndex {
            min_len,
            max_len,
            keys,
            ent,
            data: Vec::new(),
            blk_off: Vec::new(),
            blk_base: Vec::new(),
            blk_w: Vec::new(),
            flat: postings,
            delta: FxMap::default(),
            base_ids,
            delta_ids: 0,
            files_at_merge: 0,
        };
        idx.pack_flat();
        idx.base_ids = idx.base_ids_from_ent();
        idx
    }

    /// 落盘前把增量段并进基线，保证快照里只有一份数据。
    pub fn merge_delta(&mut self) {
        if !self.delta.is_empty() {
            self.compact();
        }
    }
}

/// 两个升序 u32 列表求交（就地写回 `cur`，去重），返回长度。
pub fn intersect_sorted(cur: &mut Vec<u32>, src: &[u32]) -> u32 {
    let mut w = 0usize;
    let (mut a, mut b) = (0usize, 0usize);
    while a < cur.len() && b < src.len() {
        let x = cur[a];
        let y = src[b];
        if x < y {
            a += 1;
        } else if x > y {
            b += 1;
        } else {
            cur[w] = x;
            w += 1;
            a += 1;
            b += 1;
        }
    }
    cur.truncate(w);
    w as u32
}

/// 两个升序 u32 列表归并（去重）到 `out`。
fn merge_two(a: &[u32], b: &[u32], out: &mut Vec<u32>) {
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() || j < b.len() {
        if j >= b.len() || (i < a.len() && a[i] < b[j]) {
            out.push(a[i]);
            i += 1;
        } else if i >= a.len() || b[j] < a[i] {
            out.push(b[j]);
            j += 1;
        } else {
            out.push(a[i]);
            i += 1;
            j += 1;
        }
    }
}

/// 与 Go `strings.ToLower` 对齐的小写化；纯 ASCII 走快路径。
pub(crate) fn lower_of(s: &str) -> String {
    if s.is_ascii() {
        s.to_ascii_lowercase()
    } else {
        s.to_lowercase()
    }
}

/// 把一个「词块」内的字符窗口刷成 `(起始字节, 结束字节)` 区间。
/// `starts` 是块内每个字符的起始字节；`chunk_end` 是块的结束字节。
fn push_windows(
    starts: &[u32],
    chunk_end: u32,
    min_len: usize,
    max_len: usize,
    out: &mut Vec<(u32, u32)>,
) {
    let n = starts.len();
    for i in 0..n {
        for len in min_len..=max_len {
            if i + len > n {
                break;
            }
            let eb = if i + len == n { chunk_end } else { starts[i + len] };
            out.push((starts[i], eb));
        }
    }
}
