//! `sfs-index`：system_file_server 索引/搜索核心的 Rust 实现（M1 只读对拍）。
//!
//! 子命令：
//!   sfs-index bench --nodes 1000000 --conc 8 --rounds 25 [--gram-max 8]
//!   sfs-index query --nodes 1000000 --kw 合同 --sort 0 --order 0 --limit 20

// M1 是只读对拍程序：增量/删除等接口保留在库里但基准程序不调用。
#![allow(dead_code)]

use sfs_index::{bench, engine, gen};

use std::env;

fn usage() -> ! {
    eprintln!(
        "用法:\n  sfs-index bench [--nodes N] [--conc C] [--rounds R] [--gram-min 1] [--gram-max 10]\n  sfs-index compact [--nodes N] [--gram-min 1] [--gram-max 10]\n  sfs-index query [--nodes N] [--kw 关键词] [--sort 0|1|2] [--order 0|1] [--offset N] [--limit N] [--ft 0|1|2]"
    );
    std::process::exit(2);
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let cmd = args.first().map(String::as_str).unwrap_or("bench");

    let mut nodes = 1_000_000usize;
    let mut conc = 8usize;
    let mut rounds = 25usize;
    let mut gram_min = 1usize;  // 对齐 Go：MinGram=1（字符窗口）
    let mut gram_max = 10usize; // 对齐 Go：MaxGram=10（字符窗口）
    let mut kw = String::from("合同");
    let mut sort_by: u8 = 0;
    let mut order: u8 = 0;
    let mut offset = 0usize;
    let mut limit = 20usize;
    let mut ft: u8 = 0;

    let mut i = 1usize;
    while i < args.len() {
        let take = |i: usize| -> &str { args.get(i + 1).map(String::as_str).unwrap_or("") };
        match args[i].as_str() {
            "--nodes" => {
                nodes = take(i).parse().unwrap_or(nodes);
                i += 2;
            }
            "--conc" => {
                conc = take(i).parse().unwrap_or(conc);
                i += 2;
            }
            "--rounds" => {
                rounds = take(i).parse().unwrap_or(rounds);
                i += 2;
            }
            "--gram-min" => {
                gram_min = take(i).parse().unwrap_or(gram_min);
                i += 2;
            }
            "--gram-max" => {
                gram_max = take(i).parse().unwrap_or(gram_max);
                i += 2;
            }
            "--kw" => {
                kw = take(i).to_string();
                i += 2;
            }
            "--sort" => {
                sort_by = take(i).parse().unwrap_or(sort_by);
                i += 2;
            }
            "--order" => {
                order = take(i).parse().unwrap_or(order);
                i += 2;
            }
            "--offset" => {
                offset = take(i).parse().unwrap_or(offset);
                i += 2;
            }
            "--limit" => {
                limit = take(i).parse().unwrap_or(limit);
                i += 2;
            }
            "--ft" => {
                ft = take(i).parse().unwrap_or(ft);
                i += 2;
            }
            "-h" | "--help" => usage(),
            other => {
                eprintln!("未知参数: {other}");
                usage();
            }
        }
    }

    match cmd {
        "bench" => bench::run(nodes, conc, rounds, gram_min, gram_max),
        "compact" => bench::compact_run(nodes, gram_min, gram_max),
        "query" => {
            let (e, build) = gen::build_tree(nodes, gram_min, gram_max);
            let (rss, hwm) = bench::rss_kb();
            println!(
                "建库 {} ms，RSS {} MB，峰值 {} MB",
                build.as_millis(),
                rss / 1024,
                hwm / 1024
            );
            let mut q = engine::Query::default();
            q.keywords = if kw.is_empty() { Vec::new() } else { vec![kw.clone()] };
            q.sort_by = sort_by;
            q.sort_order = order;
            q.file_type = ft;
            q.offset = offset;
            q.limit = limit;
            let out = e.search(&q);
            println!("total={} 返回={} 条", out.total, out.ids.len());
            println!("  分阶段: {}", engine::timing::report());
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
        "check" => {
            // 自检：用暴力扫描（to_lowercase + contains）核对倒排算出的总数
            let (e, build) = gen::build_tree(nodes, gram_min, gram_max);
            let low = kw.to_lowercase();
            let mut brute = 0u64;
            let mut hit: Vec<bool> = vec![false; e.store.len() as usize];
            for id in 0..e.store.len() as u32 {
                if !e.store.alive[id as usize] {
                    continue;
                }
                if e.name_of(id).to_lowercase().contains(&low) {
                    hit[id as usize] = true;
                    brute += 1;
                }
            }
            let mut q = engine::Query::default();
            q.keywords = vec![kw.clone()];
            let out = e.search(&q);
            println!(
                "建库 {} ms  关键词 {:?}: 暴力={} 索引={}",
                build.as_millis(),
                kw,
                brute,
                out.total
            );
            // 差异定位：索引候选集里、暴力扫描没命中的 id（假阳性）
            let cand = e.debug_candidates(&q);
            let mut fp = 0usize;
            for &id in cand.iter() {
                if !hit[id as usize] {
                    fp += 1;
                    if fp <= 3 {
                        println!("  假阳性 id={} name={}", id, e.name_of(id));
                    }
                }
            }
            let mut miss = 0usize;
            for (id, &h) in hit.iter().enumerate() {
                if h && cand.binary_search(&(id as u32)).is_err() {
                    miss += 1;
                    if miss <= 3 {
                        println!("  漏掉 id={} name={}", id, e.name_of(id as u32));
                    }
                }
            }
            println!("  候选集 {} 条：假阳性 {} 漏掉 {}", cand.len(), fp, miss);
        }
        _ => usage(),
    }
}
