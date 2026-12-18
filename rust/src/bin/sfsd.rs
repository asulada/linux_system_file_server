//! `sfsd` 入口：读配置 → 起服务。
//!
//! 与 Go 版并存，监听 19102，Go 仍占 9102，方便对拍。
//!
//! ```bash
//! sfsd -c go.yaml -l 0.0.0.0:19102 -r /data/A -r /data/B
//! ```

use std::process::exit;

use sfs_index::server::{self, Config};

fn usage_text() -> &'static str {
    "用法: sfsd [选项]
  -c, --config <path>   配置文件，默认 go.yaml（读取完整配置）
  -l, --listen <addr>   监听地址，覆盖配置，默认 0.0.0.0:19102
  -r, --root <dir>      索引根目录，可重复，覆盖配置里的 roots
  -t, --threads <n>     工作线程数，默认 8
  --loose               关闭严格关键词模式
  --rescan              人工全盘重扫：删掉快照、增量段与 .needs-rescan 标记后冷启动扫一遍（唯一的重扫入口）
  -h, --help            显示本帮助

首次启动会在 -c 配置文件同目录生成 root-types.yaml（可用配置项 rootConfigPath 改路径），
每个监控路径一条记录，可手动改成 mount（必须是挂载盘）或 normal（普通路径），重启生效。"
}

fn usage() {
    eprintln!("{}", usage_text());
}

/// 进程级禁用透明大页（THP）：避免 `malloc_trim` 释放/拆开大页后，
/// khugepaged 再把带空洞的匿名 VMA 折叠回 2MB 大页导致 VmRSS 回升。
/// 只影响本进程，不改宿主机 `/sys/kernel/mm/transparent_hugepage` 设置。
#[cfg(target_os = "linux")]
fn disable_process_thp() {
    const PR_SET_THP_DISABLE: libc::c_int = 41;
    let rc = unsafe {
        libc::prctl(
            PR_SET_THP_DISABLE,
            1 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
        )
    };
    if rc == 0 {
        eprintln!("[sfsd] 已禁用本进程透明大页（prctl PR_SET_THP_DISABLE）");
    } else {
        eprintln!(
            "[sfsd] 警告：禁用本进程透明大页失败（{}），继续启动",
            std::io::Error::last_os_error()
        );
    }
}

#[cfg(not(target_os = "linux"))]
fn disable_process_thp() {}

fn main() {
    disable_process_thp();
    let mut cfg_path = "go.yaml".to_string();
    let mut listen: Option<String> = None;
    let mut roots: Vec<String> = Vec::new();
    let mut threads: Option<usize> = None;
    let mut loose = false;
    let mut rescan = false;

    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "-c" | "--config" => match args.next() {
                Some(v) => cfg_path = v,
                None => {
                    usage();
                    exit(2);
                }
            },
            "-l" | "--listen" => listen = args.next(),
            "-r" | "--root" => {
                if let Some(v) = args.next() {
                    roots.push(v);
                }
            }
            "-t" | "--threads" => {
                threads = args.next().and_then(|v| v.parse().ok());
            }
            "--loose" => loose = true,
            "--rescan" => rescan = true,
            "-h" | "--help" => {
                usage();
                return;
            }
            other => {
                eprintln!("未知参数: {other}");
                usage();
                exit(2);
            }
        }
    }

    // 配置文件不存在时按默认值走（Go 的 LoadConfig 也是「文件不存在就用默认」），
    // 只有显式 `-c` 指定了路径却读不出来才算错。
    let mut cfg = match Config::load(&cfg_path) {
        Ok(c) => c,
        Err(e) => {
            if std::path::Path::new(&cfg_path).exists() {
                eprintln!("{e}");
                exit(1);
            }
            eprintln!("[sfsd] 未找到 {cfg_path}，使用默认配置");
            Config { ..Default::default() }
        }
    };
    if let Some(l) = listen {
        cfg.listen = l;
    }
    if !roots.is_empty() {
        cfg.roots = roots;
    }
    if let Some(t) = threads {
        cfg.threads = t;
    }
    if loose {
        cfg.strict_keywords = false;
    }
    cfg.rescan = rescan;
    if cfg.roots.is_empty() {
        eprintln!("没有配置索引根目录（go.yaml 的 roots 或 -r 参数）");
        exit(1);
    }
    if cfg.root_config_path.trim().is_empty() {
        let dir = std::path::Path::new(&cfg_path)
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        cfg.root_config_path = dir
            .join(server::rootcfg::DEFAULT_FILE_NAME)
            .to_string_lossy()
            .into_owned();
    }

    if let Err(e) = server::serve(cfg) {
        eprintln!("[sfsd] 退出: {e}");
        exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::usage_text;

    #[test]
    fn help_text_matches_supported_options() {
        let help = usage_text();
        assert!(help.contains("读取完整配置"), "帮助应说明读取完整配置");
        assert!(!help.contains("只读 roots"), "帮助不应再写只读部分字段");
        for option in [
            "--config",
            "--listen",
            "--root",
            "--threads",
            "--loose",
            "--rescan",
            "--help",
        ] {
            assert!(help.contains(option), "帮助缺少参数说明：{option}");
        }
        assert!(
            help.contains(".needs-rescan"),
            "--rescan 应说明会删除 .needs-rescan 标记"
        );
    }
}
