//! 节点存储：结构体数组（SoA），**内部 id 就是数组下标（u32）**。
//! 替代 Go 侧的 `map[uint64]*FileNode`：1M 节点下 SoA 约 30MB，map 要 100MB+。
//!
//! 对外暴露的 id 是 `stable`（u64，自增、永不复用、目录带 `IS_DIR_MASK` 高位），
//! 语义与 Go 的 `Nodes` 键一致（`main/file_entity.go:70`）。下标只活在引擎内部：
//! `compact()` 会重排下标，`stable` 不受影响，所以前端分页、历史记录、无效集合
//! 都按 stable 走。

use std::collections::HashMap;
use std::hash::BuildHasherDefault;

use crate::ngram::FxHasher;

/// 对外 id → 槽位的哈希表（复用倒排那套 Fx 哈希，避免 SipHash 拖慢热路径）。
type FxMap<V> = HashMap<u64, V, BuildHasherDefault<FxHasher>>;

pub const NO_NODE: u32 = u32::MAX;

/// 目录位：与 Go 的 `IsDirMask` 相同（`main/file_entity.go:70`）。
pub const IS_DIR_MASK: u64 = 1 << 63;

pub struct NodeStore {
    pub alive: Vec<bool>,
    pub name_off: Vec<u32>,
    pub name_len: Vec<u32>,
    pub parent: Vec<u32>,
    pub first_child: Vec<u32>,
    pub next_sibling: Vec<u32>,
    pub size: Vec<u64>,
    pub mtime: Vec<i64>,
    pub is_dir: Vec<bool>,
    /// 存活节点数（`len() - live()` 就是墓碑数）。删除只翻 `alive` 位，靠它记账，
    /// 否则每次判断要不要回收都要扫一遍 `alive`。
    pub live: usize,
    /// 槽位 → 对外 id（u64，自增 + 目录高位）。与 `alive` 等长。
    pub stable: Vec<u64>,
    /// 对外 id → 槽位。删除后摘掉（同一路径重建会拿到新的 stable id）。
    pub by_stable: FxMap<u32>,
    /// 下一个可分配的对外 id（单调递增，`compact()` 不回退）。
    pub next_stable: u64,
}

impl NodeStore {
    pub fn with_capacity(n: usize) -> Self {
        Self {
            alive: Vec::with_capacity(n),
            name_off: Vec::with_capacity(n),
            name_len: Vec::with_capacity(n),
            parent: Vec::with_capacity(n),
            first_child: Vec::with_capacity(n),
            next_sibling: Vec::with_capacity(n),
            size: Vec::with_capacity(n),
            mtime: Vec::with_capacity(n),
            is_dir: Vec::with_capacity(n),
            live: 0,
            stable: Vec::with_capacity(n),
            by_stable: FxMap::default(),
            next_stable: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.alive.len()
    }

    pub fn is_empty(&self) -> bool {
        self.alive.is_empty()
    }

    /// 追加一个节点，返回其**内部下标**（对外 id 用 `stable_of`）。父节点的 children 链表头插。
    #[allow(clippy::too_many_arguments)]
    pub fn push(
        &mut self,
        name_off: u32,
        name_len: u32,
        parent: u32,
        size: u64,
        mtime: i64,
        is_dir: bool,
    ) -> u32 {
        let sid = self.next_stable;
        self.next_stable += 1;
        let sid = if is_dir { sid | IS_DIR_MASK } else { sid };
        self.push_stable(sid, name_off, name_len, parent, size, mtime, is_dir)
    }

    /// 同 `push`，但指定对外 id（`compact()` 搬槽位、快照加载都用它保住 id）。
    #[allow(clippy::too_many_arguments)]
    pub fn push_stable(
        &mut self,
        sid: u64,
        name_off: u32,
        name_len: u32,
        parent: u32,
        size: u64,
        mtime: i64,
        is_dir: bool,
    ) -> u32 {
        let id = self.alive.len() as u32;
        self.stable.push(sid);
        self.by_stable.insert(sid, id);
        self.alive.push(true);
        self.name_off.push(name_off);
        self.name_len.push(name_len);
        self.parent.push(parent);
        self.first_child.push(NO_NODE);
        self.next_sibling.push(NO_NODE);
        self.size.push(size);
        self.mtime.push(mtime);
        self.is_dir.push(is_dir);
        self.live += 1;
        let plain = sid & !IS_DIR_MASK;
        if plain >= self.next_stable {
            self.next_stable = plain + 1;
        }
        if parent != NO_NODE {
            let old_first = self.first_child[parent as usize];
            self.first_child[parent as usize] = id;
            self.next_sibling[id as usize] = old_first;
        }
        id
    }

    /// 标记删除（下标不回收，对外 id 也不同时摘掉）。
    pub fn remove(&mut self, id: u32) {
        if (id as usize) < self.alive.len() && self.alive[id as usize] {
            self.alive[id as usize] = false;
            self.live = self.live.saturating_sub(1);
            let sid = self.stable[id as usize];
            self.by_stable.remove(&sid);
        }
    }

    /// 只改 size/mtime（内容变了、名字没变，或者改名后重挂）。
    pub fn set_meta(&mut self, id: u32, size: u64, mtime: i64) {
        self.size[id as usize] = size;
        self.mtime[id as usize] = mtime;
    }

    /// 把节点从父目录的子链表里摘下来（`next_sibling` 是单链表，得从父节点开始找前驱）。
    ///
    /// 复杂度是 O(兄弟数)，和 Go 的 `TreeMap[parent][id] = struct{}{}` 那种 map 不同；
    /// 目录下几万个文件时改名会走一遍这条链，但只用一次，不随子树规模增长。
    pub fn detach(&mut self, id: u32) {
        let p = self.parent[id as usize];
        if p == NO_NODE {
            return;
        }
        let mut prev = NO_NODE;
        let mut cur = self.first_child[p as usize];
        while cur != NO_NODE && cur != id {
            prev = cur;
            cur = self.next_sibling[cur as usize];
        }
        if cur != id {
            return;
        }
        let nxt = self.next_sibling[id as usize];
        if prev == NO_NODE {
            self.first_child[p as usize] = nxt;
        } else {
            self.next_sibling[prev as usize] = nxt;
        }
        self.next_sibling[id as usize] = NO_NODE;
        self.parent[id as usize] = NO_NODE;
    }

    /// 挂到新父目录下（头插，O(1)），并改名字。
    pub fn attach(&mut self, id: u32, parent: u32, name_off: u32, name_len: u32) {
        self.parent[id as usize] = parent;
        self.name_off[id as usize] = name_off;
        self.name_len[id as usize] = name_len;
        if parent != NO_NODE {
            let old_first = self.first_child[parent as usize];
            self.first_child[parent as usize] = id;
            self.next_sibling[id as usize] = old_first;
        }
    }

    /// 对外 id。墓碑也返回原值（历史/日志用）。
    #[inline]
    pub fn stable_of(&self, id: u32) -> u64 {
        self.stable.get(id as usize).copied().unwrap_or(0)
    }

    /// 对外 id → 内部下标；已删或不存在返回 `None`。
    ///
    /// 目录在 `stable` 里带 `IS_DIR_MASK` 高位，而 Go 把同样的 id **不带位**发给前端
    /// （`main/file_entity.go:70` 的 `IsDirMask` 只用在 `Nodes` 键上，JSON 里是裸 id），
    /// 所以两种形态都查一遍。
    #[inline]
    pub fn index_of(&self, sid: u64) -> Option<u32> {
        if let Some(&i) = self.by_stable.get(&sid) {
            return Some(i);
        }
        self.by_stable.get(&(sid | IS_DIR_MASK)).copied()
    }

    /// 发给前端的 id：与 Go 一致，目录**不带**高位（`stable` 里那份带位，只给内部用）。
    #[inline]
    pub fn public_id(&self, id: u32) -> u64 {
        self.stable_of(id) & !IS_DIR_MASK
    }

    /// 直接指定对外 id（快照加载用；调用方负责同时推进 `next_stable`）。
    pub fn adopt_stable(&mut self, id: u32, sid: u64) {
        if let Some(&cur) = self.stable.get(id as usize) {
            self.by_stable.remove(&cur);
            self.stable[id as usize] = sid;
            self.by_stable.insert(sid, id);
            let plain = sid & !IS_DIR_MASK;
            if plain >= self.next_stable {
                self.next_stable = plain + 1;
            }
        }
    }

    /// 存活节点数。
    pub fn live(&self) -> usize {
        self.live
    }

    // ---------- 快照存取 ----------

    /// 各列（快照按列落盘，加载时整体重建 `by_stable`）。
    #[allow(clippy::type_complexity)]
    pub fn columns(
        &self,
    ) -> (
        &[bool],
        &[u32],
        &[u32],
        &[u32],
        &[u32],
        &[u32],
        &[u64],
        &[i64],
        &[bool],
        &[u64],
        u64,
    ) {
        (
            &self.alive,
            &self.name_off,
            &self.name_len,
            &self.parent,
            &self.first_child,
            &self.next_sibling,
            &self.size,
            &self.mtime,
            &self.is_dir,
            &self.stable,
            self.next_stable,
        )
    }

    /// 从快照恢复（列长度必须一致）。
    #[allow(clippy::too_many_arguments)]
    pub fn from_columns(
        alive: Vec<bool>,
        name_off: Vec<u32>,
        name_len: Vec<u32>,
        parent: Vec<u32>,
        first_child: Vec<u32>,
        next_sibling: Vec<u32>,
        size: Vec<u64>,
        mtime: Vec<i64>,
        is_dir: Vec<bool>,
        stable: Vec<u64>,
        next_stable: u64,
    ) -> Result<Self, String> {
        let n = alive.len();
        if [
            name_off.len(),
            name_len.len(),
            parent.len(),
            first_child.len(),
            next_sibling.len(),
            size.len(),
            mtime.len(),
            is_dir.len(),
            stable.len(),
        ]
        .iter()
        .any(|&l| l != n)
        {
            return Err("快照列长度不一致".to_string());
        }
        let mut by_stable: FxMap<u32> = FxMap::default();
        by_stable.reserve(n / 4);
        let live = alive.iter().filter(|&&a| a).count();
        for id in 0..n {
            if alive[id] {
                by_stable.insert(stable[id], id as u32);
            }
        }
        Ok(NodeStore {
            alive,
            name_off,
            name_len,
            parent,
            first_child,
            next_sibling,
            size,
            mtime,
            is_dir,
            live,
            stable,
            by_stable,
            next_stable,
        })
    }

    /// 墓碑数（已删但槽位还占着的节点）。
    pub fn dead(&self) -> usize {
        self.alive.len().saturating_sub(self.live)
    }

    pub fn children(&self, id: u32) -> Children<'_> {
        if id == NO_NODE || id as usize >= self.alive.len() {
            return Children {
                store: self,
                next: NO_NODE,
            };
        }
        Children {
            store: self,
            next: self.first_child[id as usize],
        }
    }

    /// 子树 id 集合（含 root 自身）。走 children 链表一次 O(子树大小)。
    pub fn subtree(&self, root: u32, out: &mut Vec<u32>) {
        out.clear();
        if root == NO_NODE || root as usize >= self.alive.len() {
            return;
        }
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            out.push(id);
            let mut c = self.first_child[id as usize];
            while c != NO_NODE {
                stack.push(c);
                c = self.next_sibling[c as usize];
            }
        }
    }

    /// 节点自身占用的字节数（不含名字池）。
    pub fn bytes(&self) -> u64 {
        self.alive.capacity() as u64
            + 4 * self.name_off.capacity() as u64
            + 4 * self.name_len.capacity() as u64
            + 4 * self.parent.capacity() as u64
            + 4 * self.first_child.capacity() as u64
            + 4 * self.next_sibling.capacity() as u64
            + 8 * self.size.capacity() as u64
            + 8 * self.mtime.capacity() as u64
            + self.is_dir.capacity() as u64
            // 对外 id 层：slot→stable 每节点 8B，stable→slot 的哈希表按 ~24B/条估
            + 8 * self.stable.capacity() as u64
            + 24 * self.by_stable.len() as u64
    }
}

pub struct Children<'a> {
    store: &'a NodeStore,
    next: u32,
}

impl<'a> Iterator for Children<'a> {
    type Item = u32;

    fn next(&mut self) -> Option<u32> {
        if self.next == NO_NODE {
            return None;
        }
        let id = self.next;
        self.next = self.store.next_sibling[id as usize];
        Some(id)
    }
}
