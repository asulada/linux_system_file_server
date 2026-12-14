//! 已废用的全库预排数组占位。
//!
//! 历史：`search` 沿三份「按 mtime/name/size 排好的全库 id 数组」扫描取页，靠提前退出
//! 省掉对候选集排序。代价是每次结构变动都要 3 趟 O(n log n) 全量重排——207k 档
//! 实测 178ms，churn 期每秒一次，把 p90 打到 178ms，而收益只在小页 + 稀疏命中时成立。
//!
//! 现在 `Engine::search` 只对候选集排序（Go `sortResults` 口径 + 有界选择），
//! 这三份数组不再构建、不参与查询；保留结构只为不打断快照/回收的字段接线，
//! 下一步整体删除（`snapshot` 的读盘校验与 `compact` 的 `remap_arr` 一起清）。

use crate::node::NodeStore;
use crate::pool::NamePool;

#[derive(Default)]
pub struct SortIndexes {
    pub by_time: Vec<u32>,
    pub by_name: Vec<u32>,
    pub by_size: Vec<u32>,
}

impl SortIndexes {
    /// 不再构建：返回空表（调用方仍可持有，查询不再依赖）。
    pub fn build(_store: &NodeStore, _pool: &NamePool) -> Self {
        Self::default()
    }

    pub fn bytes(&self) -> u64 {
        4 * (self.by_time.capacity() + self.by_name.capacity() + self.by_size.capacity()) as u64
    }

    /// 与 `build` 一致的增量入口（保留签名，内部不再维护顺序）。
    #[allow(dead_code)]
    pub fn insert_node(
        &mut self,
        _store: &NodeStore,
        _pool: &NamePool,
        _id: u32,
    ) -> (usize, usize, usize) {
        (0, 0, 0)
    }
}
