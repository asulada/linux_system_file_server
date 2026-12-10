//! `sfs_index`：system_file_server 的索引核心与服务层实现。
//!
//! - `engine` / `ngram` / `node` / `pool` / `sortidx`：纯内存索引（对齐 Go 的
//!   `main/file_index.go` 语义，见 `docs/rust重写设计.md`）。
//! - `server`：服务层 `sfsd`（对齐 Go 的 Gin 路由，见 `docs/rust服务层设计.md`）。
//!
//! 两个可执行文件：`sfs-index`（bench / check 对拍）、`sfsd`（HTTP 服务）。

// 索引层的增量/删除接口在阶段 1 未被服务层全部调用。
#![allow(dead_code)]

pub mod bench;
pub mod engine;
pub mod gen;
pub mod ngram;
pub mod node;
pub mod persist;
pub mod pool;
pub mod server;
pub mod sortidx;
