//! WAL 与增量段：运行期变更的追加日志。
//!
//! 目的：快照只在「定时」或「阈值」时落盘，两次落盘之间的增删改都只在内存里，
//! 进程被 kill -9 就全丢了。WAL 把每次结构变更按 **stable id** 追加写盘，重启时
//! 顺序重放，恢复到崩溃前一刻。
//!
//! 与 Go 的对应关系：Go 用 `SubmitWAL` 队列 + `WALEntry{Op,...}`（`main/file_save.go:110`
//! 起的 `OpUpsert/OpDelete/...`），checkpoint 时把脏集合写成 `index.db.N.delta`
//! （`main/file_delta.go:183` 的 `SaveDelta`）。这里用**同一套记录格式**做两件事：
//!
//! - `SFSWAL01` = 正在追加的活动日志（崩溃恢复用）；
//! - `SFSDLT01` = checkpoint 时把活动日志**整段封存**下来的增量段（重启时按序号
//!   依次重放），批量不重写 350MB 基线。
//!
//! 两者的记录体完全一致（`op` + payload），所以读盘代码只有一份，封存只是
//! 「改名 + 重开」——不解析、不重编码，几毫秒完成。
//!
//! 记录只有两种 —— **upsert 与 delete**：
//! - 重命名/移动在引擎层就是「删掉旧子树 + 按新路径重建」，两条记录天然覆盖；
//! - 记录里带 `parent_stable`，所以不需要路径解析，重放直接定位。
//!
//! 幂等性：重放可以重复执行（upsert 命中已存在节点只更新元数据，delete 命中
//! 已删节点是空操作），所以「基线或增量段已落、日志还没清空」时崩溃也不会出错。
//!
//! 文件布局（小端）：
//!
//! ```text
//! magic 8B | version u32
//! [op u8][payload] *          op=1 upsert  op=2 delete
//! upsert: stable u64 | parent_stable u64 | size u64 | mtime i64 | is_dir u8 | name_len u32 | name
//! delete: stable u64
//! ```

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

const MAGIC: &[u8; 8] = b"SFSWAL01";
/// 增量段的魔数：格式与 WAL 相同，只是「已封存、不再追加」。
pub const DELTA_MAGIC: &[u8; 8] = b"SFSDLT01";
const VERSION: u32 = 1;
const OP_UPSERT: u8 = 1;
const OP_DELETE: u8 = 2;

/// 日志里的一条变更。
pub enum Record {
    Upsert {
        stable: u64,
        parent_stable: u64,
        name: String,
        size: u64,
        mtime: i64,
        is_dir: bool,
    },
    Delete {
        stable: u64,
    },
}

/// 只追加、不 rollback 的日志文件。
///
/// `file` 是 `Option`：封存（`seal`）要先关句柄再改名，Windows 上改不了打开中的文件，
/// Linux 虽允许但关掉更省心。
pub struct Wal {
    file: Option<File>,
    path: PathBuf,
    bytes: u64,
    /// 攒批缓冲，对齐 Go 的 `WALAsyncWriter`（`main/file_save.go:720` 那套
    /// `bufio` 32KB）。攒满一次 `write_all`，崩溃最多丢这一批——和 Go 同量级。
    ///
    /// 与 Go 的差别只有一个：Go 用独立协程 + 通道异步写，这里在**调用方线程**里
    /// 攒，flush 发生在「攒满 / 定时 100ms / 事件批结尾 / checkpoint / 封存 / 退出」六处。
    /// 省掉一个通道、一个协程，也省掉「通道里排队的记录算不算丢」这个问题。
    buf: Vec<u8>,
    /// 攒批上限（配置 `walBufBytes`，默认 32KB）
    buf_cap: usize,
    /// 缓冲里有没有还没落盘的记录。给 100ms 定时线程一个**无锁**的判据，
    /// 免得每 100ms 为了看一眼空缓冲去抢写锁。
    dirty: Arc<AtomicBool>,
}

/// 攒批上限，与 Go 的 `bufio.NewWriterSize(w, 32*1024)` 对齐。
pub const DEFAULT_BUF_CAP: usize = 32 * 1024;

impl Wal {
    /// 打开（或新建）日志，`create` 语义：文件不存在就写头，已存在不截断。
    pub fn open(path: &Path) -> io::Result<Self> {
        Self::open_with(path, DEFAULT_BUF_CAP)
    }

    /// 同 `open`，攒批缓冲大小由配置给（`walBufBytes`，默认 32KB）。
    pub fn open_with(path: &Path, buf_cap: usize) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(path)?;
        let len = file.metadata()?.len();
        let bytes = if len == 0 {
            let mut head = Vec::with_capacity(12);
            head.extend_from_slice(MAGIC);
            head.extend_from_slice(&VERSION.to_le_bytes());
            file.write_all(&head)?;
            file.sync_data()?;
            head.len() as u64
        } else {
            file.seek(SeekFrom::End(0))?;
            len
        };
        Ok(Wal {
            file: Some(file),
            path: path.to_path_buf(),
            bytes,
            buf: Vec::with_capacity(buf_cap),
            buf_cap,
            dirty: Arc::new(AtomicBool::new(false)),
        })
    }

    /// 缓冲里有未落盘的记录？定时线程先看这个再决定要不要抢写锁。
    pub fn pending(&self) -> bool {
        self.dirty.load(Ordering::Relaxed)
    }

    /// 当前日志字节数（含头）。checkpoint 判据用它。
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// 日志里有内容（不只是文件头）。
    pub fn is_empty(&self) -> bool {
        self.bytes <= 12
    }

    #[allow(clippy::too_many_arguments)]
    pub fn append_upsert(
        &mut self,
        stable: u64,
        parent_stable: u64,
        name: &str,
        size: u64,
        mtime: i64,
        is_dir: bool,
    ) -> io::Result<()> {
        let name = name.as_bytes();
        self.buf.push(OP_UPSERT);
        self.buf.extend_from_slice(&stable.to_le_bytes());
        self.buf.extend_from_slice(&parent_stable.to_le_bytes());
        self.buf.extend_from_slice(&size.to_le_bytes());
        self.buf.extend_from_slice(&mtime.to_le_bytes());
        self.buf.push(is_dir as u8);
        self.buf.extend_from_slice(&(name.len() as u32).to_le_bytes());
        self.buf.extend_from_slice(name);
        self.maybe_flush()
    }

    pub fn append_delete(&mut self, stable: u64) -> io::Result<()> {
        self.buf.push(OP_DELETE);
        self.buf.extend_from_slice(&stable.to_le_bytes());
        self.maybe_flush()
    }

    /// 缓冲攒到 `buf_cap` 就落一次盘（对齐 Go 的 bufio 自动 flush）。
    fn maybe_flush(&mut self) -> io::Result<()> {
        if !self.buf.is_empty() {
            self.dirty.store(true, Ordering::Relaxed);
        }
        self.bytes += self.buf.len() as u64;
        if self.buf.len() >= self.buf_cap {
            self.flush()?;
        }
        Ok(())
    }

    /// 把缓冲里的记录落到文件（不等 fsync，Go 也只是 `Flush()` 到内核）。
    pub fn flush(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            self.dirty.store(false, Ordering::Relaxed);
            return Ok(());
        }
        let f = self
            .file
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "WAL 句柄已关闭"))?;
        f.write_all(&self.buf)?;
        self.buf.clear();
        self.dirty.store(false, Ordering::Relaxed);
        Ok(())
    }

    /// 落盘并 `fdatasync`。对齐 Go 的 100ms ticker（`main/file_save.go:739-766`
    /// 那里 `Flush()` 之后紧跟 `file.Sync()`）：批粒度不 fsync，定时抓一次，
    /// 掉电最多丢 100ms 的变更。
    pub fn flush_sync(&mut self) -> io::Result<()> {
        self.flush()?;
        if let Some(f) = self.file.as_mut() {
            f.sync_data()?;
        }
        Ok(())
    }

    /// checkpoint 成功后调用：只留下文件头（等价于清空）。
    pub fn truncate(&mut self) -> io::Result<()> {
        // 整份日志都要清，缓冲里的记录也一起丢（它们是即将被快照覆盖的那部分）
        self.buf.clear();
        self.dirty.store(false, Ordering::Relaxed);
        let f = self
            .file
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "WAL 句柄已关闭"))?;
        f.set_len(0)?;
        f.seek(SeekFrom::Start(0))?;
        let mut head = Vec::with_capacity(12);
        head.extend_from_slice(MAGIC);
        head.extend_from_slice(&VERSION.to_le_bytes());
        f.write_all(&head)?;
        f.sync_data()?;
        self.bytes = head.len() as u64;
        Ok(())
    }

    /// 把当前日志**整段封存**成增量段 `target`，然后从空日志重新开始。
    ///
    /// 只做「flush → 关句柄 → 改魔数 → rename → 重开」，不解析不重编码，
    /// 所以 16MB 日志封存也是毫秒级。失败时原日志仍然可用（返回错误，调用方保留 WAL）。
    pub fn seal(&mut self, target: &Path) -> io::Result<()> {
        // 缓冲里的记录必须先落到文件，否则封存出来的增量段会缺尾巴
        self.flush()?;
        let mut f = self
            .file
            .take()
            .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "WAL 句柄已关闭"))?;
        f.sync_data()?;
        // 魔数改成 SFSDLT01：以后有人拿着它当 WAL 打开会被识别成增量段
        f.seek(SeekFrom::Start(0))?;
        f.write_all(DELTA_MAGIC)?;
        f.sync_data()?;
        drop(f);
        if let Err(e) = std::fs::rename(&self.path, target) {
            // 改名失败就把日志恢复成可追加状态，别把活动日志留在半封存状态
            self.file = Some(OpenOptions::new().read(true).write(true).open(&self.path)?);
            if let Some(f) = self.file.as_mut() {
                f.seek(SeekFrom::Start(0))?;
                f.write_all(MAGIC)?;
                f.seek(SeekFrom::End(0))?;
            }
            return Err(e);
        }
        self.file = Some(
            OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(true)
                .open(&self.path)?,
        );
        if let Some(f) = self.file.as_mut() {
            let mut head = Vec::with_capacity(12);
            head.extend_from_slice(MAGIC);
            head.extend_from_slice(&VERSION.to_le_bytes());
            f.write_all(&head)?;
            f.sync_data()?;
        }
        self.bytes = 12;
        Ok(())
    }

    /// 丢掉前 `offset` 字节（这部分已经进了快照），保留其后的记录。
    ///
    /// `offset` 必须是帧边界：`bytes()` 只在整帧写完之后推进，调用方直接用它即可。
    /// 做法是「读回整份 → 写文件头 + 尾部」，日志本身很小，重写一次可以接受。
    pub fn discard_prefix(&mut self, offset: u64) -> io::Result<()> {
        self.flush()?;
        let all = std::fs::read(&self.path)?;
        if all.len() as u64 <= offset {
            return self.truncate();
        }
        let tail = &all[offset as usize..];
        let mut buf = Vec::with_capacity(12 + tail.len());
        buf.extend_from_slice(MAGIC);
        buf.extend_from_slice(&VERSION.to_le_bytes());
        buf.extend_from_slice(tail);
        {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&self.path)?;
            f.write_all(&buf)?;
            f.sync_data()?;
        }
        self.file = Some(OpenOptions::new().append(true).read(true).open(&self.path)?);
        self.bytes = buf.len() as u64;
        Ok(())
    }

    /// 日志文件路径。
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Wal {
    /// 进程退出/引擎析构时把缓冲里剩下的记录落下去。
    /// 走正常退出路径（checkpoint → `seal`/`truncate`）时缓冲已经是空的，这里只兜底。
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

/// 读出全部记录；**尾部半条记录直接忽略**（写完最后一条就被 kill 的常见情形）。
///
/// 同时接受 `SFSWAL01`（活动日志）与 `SFSDLT01`（封存的增量段）。
pub fn read(path: &Path) -> Result<Vec<Record>, String> {
    let mut f = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("打开日志失败 {}: {e}", path.display())),
    };
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).map_err(|e| format!("读日志失败: {e}"))?;
    parse(&buf, path)
}

/// 从字节缓冲解析记录（`read` 与测试共用）。
pub fn parse(buf: &[u8], path: &Path) -> Result<Vec<Record>, String> {
    if buf.len() < 12 {
        return Ok(Vec::new());
    }
    if &buf[0..8] != MAGIC && &buf[0..8] != DELTA_MAGIC {
        return Err(format!(
            "日志文件头不对（{}）：既不是 SFSWAL01 也不是 SFSDLT01",
            path.display()
        ));
    }
    let ver = u32::from_le_bytes(buf[8..12].try_into().unwrap());
    if ver != VERSION {
        return Err(format!("日志版本 {ver} 不认识（期望 {VERSION}）"));
    }

    let mut out = Vec::new();
    let mut p = 12usize;
    let take = |p: &mut usize, n: usize| -> Option<&[u8]> {
        if *p + n > buf.len() {
            None
        } else {
            let s = &buf[*p..*p + n];
            *p += n;
            Some(s)
        }
    };
    loop {
        if p >= buf.len() {
            break;
        }
        let start = p;
        let op = buf[p];
        p += 1;
        match op {
            OP_UPSERT => {
                let stable = match take(&mut p, 8) {
                    Some(b) => u64::from_le_bytes(b.try_into().unwrap()),
                    None => break,
                };
                let parent_stable = match take(&mut p, 8) {
                    Some(b) => u64::from_le_bytes(b.try_into().unwrap()),
                    None => break,
                };
                let size = match take(&mut p, 8) {
                    Some(b) => u64::from_le_bytes(b.try_into().unwrap()),
                    None => break,
                };
                let mtime = match take(&mut p, 8) {
                    Some(b) => i64::from_le_bytes(b.try_into().unwrap()),
                    None => break,
                };
                let is_dir = match take(&mut p, 1) {
                    Some(b) => b[0] != 0,
                    None => break,
                };
                let name_len = match take(&mut p, 4) {
                    Some(b) => u32::from_le_bytes(b.try_into().unwrap()) as usize,
                    None => break,
                };
                let name = match take(&mut p, name_len) {
                    Some(b) => String::from_utf8_lossy(b).into_owned(),
                    None => break,
                };
                out.push(Record::Upsert { stable, parent_stable, name, size, mtime, is_dir });
            }
            OP_DELETE => {
                let stable = match take(&mut p, 8) {
                    Some(b) => u64::from_le_bytes(b.try_into().unwrap()),
                    None => break,
                };
                out.push(Record::Delete { stable });
            }
            other => {
                // 不认识的操作码：文件被改过或版本错配，停止重放并报告位置
                return Err(format!(
                    "日志在第 {start} 字节遇到未知操作码 {other}，已解析 {} 条",
                    out.len()
                ));
            }
        }
    }
    Ok(out)
}
