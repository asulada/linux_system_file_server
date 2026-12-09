//! 三份预排数组（按 mtime / name / size 升序存 id）。
//! 排序查询 = 沿预排数组扫 + 位图判成员 + 凑够 offset+limit 就停，
//! 不再对结果集做 O(n log n) 排序（替代 Go 侧 `sortResults` 的 4000 万次 map 查）。

use crate::node::NodeStore;
use crate::pool::NamePool;
use std::cmp::Ordering;

pub struct SortIndexes {
    pub by_time: Vec<u32>,
    pub by_name: Vec<u32>,
    pub by_size: Vec<u32>,
}

impl SortIndexes {
    /// 全量重建（对齐 Go 侧 `RebuildAllIndexes`），O(n log n)。
    pub fn build(store: &NodeStore, pool: &NamePool) -> Self {
        let n = store.len();
        let mut ids: Vec<u32> = (0..n as u32).collect();

        ids.sort_unstable_by(|&a, &b| {
            let (ma, mb) = (store.mtime[a as usize], store.mtime[b as usize]);
            mb.cmp(&ma).then(a.cmp(&b)) // 时间新的在前；同时间用 id 稳定
        });
        let by_time = ids.clone();

        ids.sort_unstable_by(|&a, &b| {
            let na = pool.get(store.name_off[a as usize], store.name_len[a as usize]);
            let nb = pool.get(store.name_off[b as usize], store.name_len[b as usize]);
            na.as_bytes().cmp(nb.as_bytes()).then(a.cmp(&b))
        });
        let by_name = ids.clone();

        ids.sort_unstable_by(|&a, &b| {
            let (sa, sb) = (store.size[a as usize], store.size[b as usize]);
            sa.cmp(&sb).then(a.cmp(&b)) // 升序；降序由查询侧反向遍历
        });
        let by_size = ids;

        Self {
            by_time,
            by_name,
            by_size,
        }
    }

    pub fn bytes(&self) -> u64 {
        4 * (self.by_time.capacity() + self.by_name.capacity() + self.by_size.capacity()) as u64
    }

    /// 增量插入（模拟写入路径）：二分定位 + `Vec::insert` 的 O(n) 移动。
    /// 返回三条数组各自移动的元素数，用于量化写放大。
    pub fn insert_node(
        &mut self,
        store: &NodeStore,
        pool: &NamePool,
        id: u32,
    ) -> (usize, usize, usize) {
        let mtime = store.mtime[id as usize];
        let size = store.size[id as usize];
        let name = pool.get(store.name_off[id as usize], store.name_len[id as usize]);

        let mt = (mtime, id);
        let pos_t = self.by_time.partition_point(|&x| {
            (store.mtime[x as usize], x) > mt // by_time 是降序
        });

        let pos_n = self.by_name.partition_point(|&x| {
            let xn = pool.get(store.name_off[x as usize], store.name_len[x as usize]);
            match xn.as_bytes().cmp(name.as_bytes()) {
                Ordering::Less => true,
                Ordering::Greater => false,
                Ordering::Equal => x < id,
            }
        });

        let pos_s = self.by_size.partition_point(|&x| {
            (store.size[x as usize], x) < (size, id)
        });

        self.by_time.insert(pos_t, id);
        self.by_name.insert(pos_n, id);
        self.by_size.insert(pos_s, id);

        (
            self.by_time.len() - pos_t,
            self.by_name.len() - pos_n,
            self.by_size.len() - pos_s,
        )
    }

    /// 增量删除：线性查找 + `Vec::remove` 的 O(n) 移动（真实成本，不隐藏）。
    pub fn remove_node(&mut self, id: u32) -> (usize, usize, usize) {
        let mut moved = (0, 0, 0);
        if let Some(p) = self.by_time.iter().position(|&x| x == id) {
            self.by_time.remove(p);
            moved.0 = self.by_time.len() - p;
        }
        if let Some(p) = self.by_name.iter().position(|&x| x == id) {
            self.by_name.remove(p);
            moved.1 = self.by_name.len() - p;
        }
        if let Some(p) = self.by_size.iter().position(|&x| x == id) {
            self.by_size.remove(p);
            moved.2 = self.by_size.len() - p;
        }
        moved
    }
}
