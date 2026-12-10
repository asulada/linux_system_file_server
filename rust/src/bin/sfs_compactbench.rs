//! 墓碑回收的分段计时：锁外 `compact_plan()` vs 锁内 `compact_apply()`。
//!
//! 只管内存里的结构层 + 倒排，不碰磁盘。用法：
//!
//! ```text
//! sfs_compactbench [节点数] [删除比例]
//! # 例：sfs_compactbench 1000000 0.3
//! ```
//!
//! 输出三行：建库耗时、锁外准备、锁内应用；末尾核对存活数与总数是否对得上。

use sfs_index::engine::Engine;
use std::time::Instant;

fn rss_mb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS:"))
                .and_then(|l| l.split_whitespace().nth(1).and_then(|v| v.parse().ok()))
        })
        .unwrap_or(0)
        / 1024
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let n: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(200_000);
    let ratio: f64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(0.3);

    // 造目录：每 100 个文件挂一个子目录（目录名也参与倒排，更接近真实）
    let mut e = Engine::new(n + n / 100 + 8);
    let root = 0u32;
    let t_build = Instant::now();
    let mut dir = root;
    for i in 0..n {
        if i % 100 == 0 {
            dir = e.push_node(&format!("部门{}", i / 100), root, 0, 1_700_000_000, true);
        }
        let name = format!("合同扫描件_{:06}_{}.pdf", i, i % 7);
        e.push_node(&name, dir, i as u64 * 1024, 1_700_000_000 + i as i64, false);
    }
    e.finish_build();
    println!(
        "建库：{} 节点（含 {} 目录）{:.0}ms，倒排 {} 条 posting，RSS {}MB",
        e.store.len(),
        e.store.len() / 101,
        t_build.elapsed().as_millis(),
        e.ngram.posting_len(),
        rss_mb()
    );

    // 删一批：模拟 churn（只打墓碑，不动倒排/排序数组）
    let total = e.store.len() as u32;
    let kill = (total as f64 * ratio) as u32;
    let t_del = Instant::now();
    for id in 1..kill {
        e.remove(id);
    }
    let alive = e.store.alive.iter().filter(|a| **a).count();
    let (live, dead) = (alive, e.store.len() - alive);
    println!(
        "删 {} 个：{}ms，存活 {}、墓碑 {}",
        kill - 1,
        t_del.elapsed().as_millis(),
        live,
        dead
    );

    // ③ 分段：锁外准备（只持读锁，查询照常跑）
    let rss_before = rss_mb();
    let t1 = Instant::now();
    let plan = e.compact_plan();
    let plan_ms = t1.elapsed().as_millis();
    let rss_peak = rss_mb();

    // 锁内：只换指针
    let t2 = Instant::now();
    let _map = e.compact_apply(plan);
    let apply_ms = t2.elapsed().as_millis();

    let alive2 = e.store.alive.iter().filter(|a| **a).count();
    let (live2, dead2) = (alive2, e.store.len() - alive2);
    println!(
        "锁外准备 {}ms、锁内应用 {}ms；RSS {} → {}MB（峰值），回收后 {} 节点、墓碑 {}、倒排 {} 条",
        plan_ms,
        apply_ms,
        rss_before,
        rss_peak,
        live2,
        dead2,
        e.ngram.posting_len()
    );
    assert_eq!(live2, live, "存活数必须不变");
    assert_eq!(dead2, 0, "回收后不该有墓碑");
    println!("自洽：存活 {} = 回收前 {}", live2, live);
}
