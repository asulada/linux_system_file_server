//! 对拍基准：与 Go 侧 `bench_go.go` 同口径。
//! - 建库时间、建库后 RSS（VmRSS / VmHWM）
//! - 32 次冷查询（8 关键词 × 4 种 sortBy/sortOrder 组合，limit=20）
//! - 8 并发 × N 轮
//!
//! 冷查询的定义与 Go 侧一致：没有查询缓存，每个请求都从头走「候选集 → 总数 → 取页」。

use crate::engine::{Engine, Query, ORDER_ASC, ORDER_DESC, SORT_BY_NAME, SORT_BY_SIZE, SORT_BY_TIME};
use crate::gen::build_tree;
use std::time::Instant;

pub const KEYWORDS: &[&str] = &[
    "xlsx", "合同", "2021", "截图", "mp4", "Final", "日志", "报告",
];

/// 四种组合对齐 Go 侧压测脚本
pub const COMBOS: &[(u8, u8)] = &[
    (SORT_BY_TIME, ORDER_DESC),
    (SORT_BY_TIME, ORDER_ASC),
    (SORT_BY_NAME, ORDER_ASC),
    (SORT_BY_SIZE, ORDER_DESC),
];

pub fn rss_kb() -> (u64, u64) {
    let mut rss = 0u64;
    let mut hwm = 0u64;
    if let Ok(s) = std::fs::read_to_string("/proc/self/status") {
        for line in s.lines() {
            if let Some(v) = line.strip_prefix("VmRSS:") {
                rss = v.trim().split_whitespace().next().and_then(|x| x.parse().ok()).unwrap_or(0);
            } else if let Some(v) = line.strip_prefix("VmHWM:") {
                hwm = v.trim().split_whitespace().next().and_then(|x| x.parse().ok()).unwrap_or(0);
            }
        }
    }
    (rss, hwm)
}

fn mk_query(kw: &str, sort_by: u8, order: u8) -> Query {
    Query {
        keywords: vec![kw.to_string()],
        sort_by,
        sort_order: order,
        file_type: 0,
        offset: 0,
        limit: 20,
        root: None,
    }
}

pub struct BenchReport {
    pub gram_total: usize,
    pub nonempty_grams: usize,
}
pub fn run(nodes: usize, conc: usize, rounds: usize, gram_min: usize, gram_max: usize) {
    let (rss0, _) = rss_kb();
    let (e, build) = build_tree(nodes, gram_min, gram_max);
    let (rss_build, hwm_build) = rss_kb();

    let nonempty = e.ngram.gram_count();
    println!(
        "== 建库 ==\n节点数: {}\n目录数: {}\n文件数: {}\n建库用时: {} ms\n首次 RSS: {} MB\n建库后 RSS: {} MB\n峰值 RSS: {} MB (含生成阶段)\ngram 总数: {}\n非空 gram: {}\n倒排 id 总数: {}\n结构估算: {} MB",
        e.store.len(),
        e.dirs.len(),
        e.store.len() as u64 - e.dirs.len(),
        build.as_millis(),
        rss0 / 1024,
        rss_build / 1024,
        hwm_build / 1024,
        e.ngram.gram_count(),
        nonempty,
        e.ngram.posting_len(),
        e.approx_bytes() / (1024 * 1024),
    );

    // ---- 32 次冷查询 ----
    crate::engine::timing::reset();
    let mut total_us = 0u128;
    let mut max_ms = 0u128;
    let mut max_desc = String::new();
    let mut count = 0usize;
    println!("\n== 32 次冷查询（limit=20）==");
    for kw in KEYWORDS {
        for &(sb, so) in COMBOS {
            let q = mk_query(kw, sb, so);
            let t = Instant::now();
            let out = e.search(&q);
            let us = t.elapsed().as_micros();
            total_us += us;
            count += 1;
            if us / 1000 > max_ms {
                max_ms = us / 1000;
                max_desc = format!("{kw} sort_by={sb} order={so} total={}", out.total);
            }
            println!(
                "  {kw:<8} sort_by={sb} order={so} → {} ms  total={} 返回={}",
                us / 1000,
                out.total,
                out.ids.len()
            );
        }
    }
    println!(
        "  合计: {} ms / {} 次，单请求均值 {} ms，最慢 {} ms（{max_desc}）",
        total_us / 1000,
        count,
        total_us / count as u128 / 1000,
        max_ms
    );
    println!("  分阶段: {}", crate::engine::timing::report());

    // ---- 并发 ----
    if conc > 0 && rounds > 0 {
        let all: Vec<(String, u8, u8)> = KEYWORDS
            .iter()
            .flat_map(|kw| COMBOS.iter().map(move |&(sb, so)| (kw.to_string(), sb, so)))
            .collect();
        let t = Instant::now();
        std::thread::scope(|s| {
            for t_id in 0..conc {
                let all = &all;
                let e = &e;
                s.spawn(move || {
                    let mut n = 0usize;
                    for r in 0..rounds {
                        let (kw, sb, so) = &all[(t_id + r) % all.len()];
                        let q = mk_query(kw, *sb, *so);
                        let _ = e.search(&q);
                        n += 1;
                    }
                    n
                });
            }
        });
        let wall = t.elapsed();
        let qps = (conc * rounds) as f64 / wall.as_secs_f64();
        println!(
            "\n== {conc} 并发 × {rounds} 轮 ==\n墙钟: {} ms\n吞吐: {:.1} 次/秒",
            wall.as_millis(),
            qps
        );
    }

    let (rss_end, hwm_end) = rss_kb();
    println!(
        "\n== 收尾 ==\n查询后 RSS: {} MB\n进程峰值 RSS: {} MB",
        rss_end / 1024,
        hwm_end / 1024
    );
}

/// 单关键词查询（供手工核对，如 `--kw 部`）
pub fn query_one(e: &Engine, kw: &str, sort_by: u8, order: u8, offset: usize, limit: usize) {
    let q = Query {
        keywords: if kw.is_empty() { Vec::new() } else { vec![kw.to_string()] },
        sort_by,
        sort_order: order,
        file_type: 0,
        offset,
        limit,
        root: None,
    };
    let out = e.search(&q);
    println!("total={} 返回={} 条", out.total, out.ids.len());
    println!("  分阶段: {}", crate::engine::timing::report());
    for id in out.ids {
        println!(
            "  id={} name={} size={} is_dir={}",
            id,
            e.name_of(id),
            e.store.size[id as usize],
            e.store.is_dir[id as usize]
        );
    }
}

/// 墓碑回收基准：建库 → 删掉约 30% 节点（只打墓碑）→ `compact()` 重排，
/// 再逐关键词复核「搜索出来的名字集合」与回收前一致。
pub fn compact_run(nodes: usize, gram_min: usize, gram_max: usize) {
    let (mut e, build) = build_tree(nodes, gram_min, gram_max);
    let (rss_build, hwm_build) = rss_kb();
    println!(
        "建库 {:.2}s 节点 {} 个（存活 {}），RSS {:.3}GB 峰值 {:.3}GB",
        build.as_secs_f64(),
        e.store.len(),
        e.live_len(),
        rss_build as f64 / 1048576.0,
        hwm_build as f64 / 1048576.0
    );

    // 只删**文件**（目录留着，父子链不会断），约 1/3
    let mut removed = 0usize;
    for id in 1..e.store.len() {
        if !e.store.is_dir[id] && id % 3 == 0 {
            e.remove(id as u32);
            removed += 1;
        }
    }
    let (rss_dead, _) = rss_kb();
    println!(
        "打墓碑：删掉 {} 个文件，存活 {} / 槽位 {}，RSS {:.3}GB",
        removed,
        e.live_len(),
        e.store.len(),
        rss_dead as f64 / 1048576.0
    );

    // 全量关键词结果的名字集合（回收前后必须逐字节相同）；
    // 同时记下首屏 (路径, 对外 id)，用来验证「回收后同一个文件 id 不变」
    let snapshot = |e: &Engine| -> Vec<(String, u64, Vec<String>, Vec<(String, u64)>)> {
        let mut out = Vec::new();
        for kw in KEYWORDS {
            let mut names = Vec::new();
            for &(sb, ob) in COMBOS {
                let q = mk_query(kw, sb, ob);
                let r = e.search(&q);
                for id in r.ids {
                    names.push(e.name_of(id).to_string());
                }
            }
            names.sort();
            let q = mk_query(kw, SORT_BY_TIME, ORDER_DESC);
            let r = e.search(&q);
            let ids: Vec<(String, u64)> = r
                .ids
                .iter()
                .map(|&id| (crate::server::index::Service::path_of(e, id), e.stable_of(id)))
                .collect();
            out.push((kw.to_string(), r.total, names, ids));
        }
        out
    };
    let before = snapshot(&e);

    let t0 = Instant::now();
    let map = e.compact();
    let cost = t0.elapsed();
    let (rss_after, _) = rss_kb();
    println!(
        "compact 耗时 {:.1}ms：槽位 {} → {}，RSS {:.3}GB → {:.3}GB",
        cost.as_secs_f64() * 1000.0,
        map.len(),
        e.store.len(),
        rss_dead as f64 / 1048576.0,
        rss_after as f64 / 1048576.0
    );

    // 结构自检：父子链必须闭合（除 0 号根，每个存活节点都能从父节点走到）
    let mut orphans = 0usize;
    let mut reached = 0usize;
    let mut stack = vec![0u32];
    while let Some(id) = stack.pop() {
        reached += 1;
        for c in e.store.children(id) {
            stack.push(c);
        }
    }
    for id in 1..e.store.len() as u32 {
        if e.store.parent[id as usize] == crate::node::NO_NODE {
            orphans += 1;
        }
    }
    println!(
        "结构自检：存活 {}，从根遍历可达 {}，孤儿 {}",
        e.live_len(),
        reached,
        orphans
    );

    let after = snapshot(&e);
    let mut bad = 0;
    let mut id_drift = 0;
    for ((kw0, total0, names0, ids0), (_kw1, total1, names1, ids1)) in
        before.iter().zip(after.iter())
    {
        if total0 != total1 || names0 != names1 {
            bad += 1;
            println!(
                "  ✗ {}: total {} → {}，首屏名字集合 {} vs {}",
                kw0,
                total0,
                total1,
                names0.len(),
                names1.len()
            );
        } else if ids0 != ids1 {
            // 同一个文件回收后拿到了别的 id —— 前端分页/无效集合就会错位
            id_drift += 1;
            let diff = ids0
                .iter()
                .zip(ids1.iter())
                .find(|(a, b)| a != b)
                .map(|(a, b)| format!("{}: {} → {}", a.0, a.1, b.1))
                .unwrap_or_default();
            println!("  ✗ {}: 首屏 id 变了（{}）", kw0, diff);
        } else {
            println!(
                "  ✓ {}: total {}，首屏名字集合 {} 条一致，对外 id 全部不变",
                kw0,
                total0,
                names0.len()
            );
        }
    }
    println!(
        "复核：{} / {} 个关键词一致，id 漂移 {} 个",
        KEYWORDS.len() - bad,
        KEYWORDS.len(),
        id_drift
    );
}
