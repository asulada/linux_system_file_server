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
