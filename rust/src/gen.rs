//! 合成测试树：与 VM 上 `/opt/sfs-run/gen_tree.go` 的分布同一量级
//! （目录约 1%、文件 99%、名字带扩展名、mtime 分布两年、size 1KiB–50MiB）。
//! 用固定种子的 LCG，保证多次跑出同一棵树，便于跨语言/跨配置对拍。

use crate::engine::Engine;
use std::time::{SystemTime, UNIX_EPOCH};

pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed | 1)
    }

    pub fn next_u32(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) as u32
    }

    pub fn below(&mut self, n: u32) -> u32 {
        if n == 0 {
            0
        } else {
            self.next_u32() % n
        }
    }
}

/// 词表/扩展名与 Go `bench_master/main.go:91-95` 完全一致（48 词 × 7 扩展名），
/// 这样两边合成树的「关键词分布」可比：`xlsx` 命中率 ≈ 1/7、`合同` ≈ 2/48×词数。
const TOKENS: &[&str] = &[
    "合同", "协议", "报告", "总结", "计划", "方案", "预算", "决算", "发票", "凭证",
    "会议纪要", "通知", "公告", "申请", "审批", "流程", "规范", "制度", "手册", "模板",
    "甲方", "乙方", "丙方", "供应商", "客户", "员工", "部门", "财务", "人事", "行政",
    "技术", "研发", "测试", "运维", "产品", "运营", "市场", "销售", "采购", "库存",
    "季度", "年度", "月度", "周报", "汇总", "明细", "清单", "台账",
];

/// 与 Go `bench_master/main.go:95` 的 `exts` 一致（7 种）。
const EXTS: &[&str] = &[".docx", ".xlsx", ".pdf", ".txt", ".pptx", ".doc", ".csv"];

pub struct TreeGen {
    pub rng: Rng,
    pub dirs: usize,
    pub files: usize,
}

impl TreeGen {
    /// 与 Go `genNames`（`bench_master/main.go:96-108`）同名规则：
    /// 2..=5 个词直接拼接（中间无分隔符）→ `_%05d`（文件序号）→ 扩展名。
    fn file_name(&mut self, idx: u32) -> String {
        use std::fmt::Write as _;
        let cnt = 2 + self.rng.below(4);
        let mut name = String::with_capacity(40);
        for _ in 0..cnt {
            name.push_str(TOKENS[self.rng.below(TOKENS.len() as u32) as usize]);
        }
        let _ = write!(name, "_{idx:05}");
        name.push_str(EXTS[self.rng.below(EXTS.len() as u32) as usize]);
        name
    }

    fn dir_name(&mut self) -> String {
        let a = TOKENS[self.rng.below(TOKENS.len() as u32) as usize];
        let num = self.rng.below(999);
        format!("{a}{num:03}")
    }
}

/// 生成 `nodes` 个节点的树并建好全部索引。返回 (engine, 用时)。
pub fn build_tree(nodes: usize, gram_min: usize, gram_max: usize) -> (Engine, std::time::Duration) {
    let t0 = std::time::Instant::now();
    let mut e = Engine::new(nodes);
    e.ngram = crate::ngram::NgramIndex::new(gram_min, gram_max);

    let mut gen = TreeGen {
        rng: Rng::new(20261208),
        dirs: 0,
        files: 0,
    };

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let two_years = 2 * 365 * 24 * 3600i64;

    // 目录骨架：每层扇出 10，共 4 层 → 1 + 10 + 100 + 1000 + 10000 = 11111 个目录
    let mut all_dirs: Vec<u32> = vec![0]; // 0 = 根
    let mut level: Vec<u32> = vec![0];
    for _depth in 0..4 {
        let mut next = Vec::with_capacity(level.len() * 10);
        for &parent in &level {
            for _ in 0..10 {
                let name = gen.dir_name();
                let id = e.push_node(&name, parent, 0, now - (gen.rng.below(two_years as u32) as i64), true);
                next.push(id);
                all_dirs.push(id);
            }
        }
        level = next;
    }
    gen.dirs = all_dirs.len();

    // 文件：轮流挂到所有目录下
    let files = nodes.saturating_sub(all_dirs.len());
    let dl = all_dirs.len() as u32;
    for i in 0..files {
        let parent = all_dirs[(i as u32 % dl) as usize];
        let name = gen.file_name(i as u32);
        let size = 1024 + gen.rng.below(50 * 1024 * 1024);
        let mtime = now - (gen.rng.below(two_years as u32) as i64);
        e.push_node(&name, parent, size as u64, mtime, false);
    }

    e.finish_build();    (e, t0.elapsed())
}
